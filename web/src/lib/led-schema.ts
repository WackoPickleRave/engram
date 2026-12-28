import type {
  LedEffectSchemaControl,
  LedEffectVars,
  LedEffectVarValue,
} from "@/types/engram";

export const EFFECT_ID_RE = /^[A-Za-z0-9_-]{1,32}$/;
export const HEX_COLOR_RE = /^#[0-9a-fA-F]{6}$/;

export function validateEffectId(id: string): string | null {
  const trimmed = id.trim();
  if (!trimmed) {
    return "Укажите идентификатор эффекта (1–32 символа: латиница, цифры, _ или -).";
  }
  if (!EFFECT_ID_RE.test(trimmed)) {
    return "Допустимы только 1–32 символа латиницы, цифры, «_» и «-».";
  }
  return null;
}

export function resolvePaletteBounds(
  control: Extract<LedEffectSchemaControl, { type: "palette" }>
): { minStops: number; maxStops: number } {
  // Backend led_engine enforces 2..=4 stops; clamp schema hints into that safe range.
  const minStops = Math.max(2, Math.min(4, Math.floor(control.min_stops ?? 2)));
  const maxStops = Math.max(minStops, Math.min(4, Math.floor(control.max_stops ?? 4)));
  return { minStops, maxStops };
}

export function normalizeHexColor(value: unknown, fallback = "#ffffff"): string {
  if (typeof value === "string" && HEX_COLOR_RE.test(value)) {
    return value.toLowerCase();
  }
  return HEX_COLOR_RE.test(fallback) ? fallback.toLowerCase() : "#ffffff";
}

export function normalizeEffectVarValue(
  control: LedEffectSchemaControl,
  raw: unknown
): LedEffectVarValue {
  switch (control.type) {
    case "color":
      return normalizeHexColor(raw, control.default);
    case "palette": {
      const { minStops, maxStops } = resolvePaletteBounds(control);
      const source = Array.isArray(raw) ? raw : control.default;
      const valid = source
        .filter((c): c is string => typeof c === "string" && HEX_COLOR_RE.test(c))
        .map((c) => c.toLowerCase())
        .slice(0, maxStops);
      if (valid.length >= minStops) return valid;
      const fallback = control.default
        .filter((c) => HEX_COLOR_RE.test(c))
        .map((c) => c.toLowerCase())
        .slice(0, maxStops);
      return fallback.length >= minStops ? fallback : ["#00e5ff", "#ff4d00"];
    }
    case "number": {
      const n = typeof raw === "number" && Number.isFinite(raw) ? raw : control.default;
      return Math.min(control.max, Math.max(control.min, n));
    }
    case "boolean":
      return typeof raw === "boolean" ? raw : control.default;
  }
}

export function normalizeEffectVars(
  schema: Record<string, LedEffectSchemaControl>,
  vars?: LedEffectVars | null
): LedEffectVars {
  const out: LedEffectVars = {};
  for (const [key, control] of Object.entries(schema)) {
    out[key] = normalizeEffectVarValue(control, vars?.[key]);
  }
  return out;
}

export function formatStepNumber(value: number, step: number): string {
  if (!Number.isFinite(value)) return "0";
  const stepStr = String(step);
  const dot = stepStr.indexOf(".");
  const decimals = dot >= 0 ? Math.min(4, stepStr.length - dot - 1) : 0;
  return value.toFixed(decimals);
}

export function makeUniqueEffectId(baseId: string, existingIds: string[]): string {
  const existing = new Set(existingIds.map((x) => x.toLowerCase()));
  const cleanBase = baseId.replace(/[^A-Za-z0-9_-]/g, "").slice(0, 32) || "custom";
  if (!existing.has(cleanBase.toLowerCase())) return cleanBase;
  for (let n = 2; n < 100; n++) {
    const suffix = `_${n}`;
    const candidate = `${cleanBase.slice(0, 32 - suffix.length)}${suffix}`;
    if (!existing.has(candidate.toLowerCase())) return candidate;
  }
  return `custom_${Date.now().toString(36)}`.slice(0, 32);
}

export function makeCopiedEffectId(baseId: string, existingIds: string[]): string {
  const existing = new Set(existingIds.map((x) => x.toLowerCase()));
  const cleanBase = baseId.replace(/[^A-Za-z0-9_-]/g, "").slice(0, 24) || "effect";
  const first = `${cleanBase}_copy`.slice(0, 32);
  if (!existing.has(first.toLowerCase())) return first;
  for (let n = 2; n < 100; n++) {
    const suffix = `_copy_${n}`;
    const candidate = `${cleanBase.slice(0, 32 - suffix.length)}${suffix}`;
    if (!existing.has(candidate.toLowerCase())) return candidate;
  }
  return `custom_${Date.now().toString(36)}`.slice(0, 32);
}

export function buildCustomEffectTemplate(effectId: string): string {
  const safeName = effectId.trim() || "Custom Effect";
  return `({
  meta: {
    name: ${JSON.stringify(safeName)},
    description: "Custom 88-LED shader effect",
  },
  schema: {
    color_a: { type: "color", label: "Primary Color", default: "#00e5ff" },
    color_b: { type: "color", label: "Accent Color", default: "#ff4d00" },
    wave_scale: { type: "number", label: "Wave Scale", min: 0.5, max: 4.0, step: 0.1, default: 1.6 },
    include_logo: { type: "boolean", label: "Include Logo", default: true },
  },
  render(ctx, vars, state, LEDS, out) {
    const a = vars.color_a;
    const b = vars.color_b;
    const sc = vars.wave_scale;
    for (let i = 0; i < 88; i++) {
      const m = LEDS[i];
      if (m.isLogo && !vars.include_logo) continue;
      const k = 0.5 + 0.5 * Math.sin((m.nx * sc + m.ny * sc) * 2.0 - ctx.t * 2.2);
      ctx.set(
        out,
        i,
        ctx.mix(a[0], b[0], k),
        ctx.mix(a[1], b[1], k),
        ctx.mix(a[2], b[2], k)
      );
    }
  },
})`;
}
