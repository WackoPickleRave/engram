import type { LedPanel, VoiceState } from "@/types/engram";

export const VOICE_META: Record<
  VoiceState,
  {
    label: string;
    title: string;
    subtitle: string;
    tone: "neutral" | "ok" | "warn" | "error" | "accent";
    pulse: boolean;
  }
> = {
  idle: {
    label: "Готов к разговору",
    title: "Хорошо быть на связи.",
    subtitle: "Ваш голосовой ассистент рядом. Готов слушать и помогать.",
    tone: "ok",
    pulse: false,
  },
  listening: {
    label: "Слушает вас",
    title: "Слушаю внимательно.",
    subtitle: "Микрофоны Станции активны — говорите как обычно.",
    tone: "accent",
    pulse: true,
  },
  thinking: {
    label: "Думает…",
    title: "Подбираю ответ.",
    subtitle: "Обрабатываю запрос и проверяю нужные инструменты.",
    tone: "warn",
    pulse: true,
  },
  speaking: {
    label: "Отвечает",
    title: "Говорю со Станции.",
    subtitle: "Вы можете перебить меня в любой момент.",
    tone: "ok",
    pulse: true,
  },
  red_muted: {
    label: "Микрофон выключен",
    title: "Микрофон на паузе.",
    subtitle: "Нажмите кнопку на корпусе Станции 2, чтобы снова говорить.",
    tone: "error",
    pulse: false,
  },
  offline: {
    label: "Станция офлайн",
    title: "Станция не в сети.",
    subtitle: "Ожидаю переподключения по локальному ESPHome API.",
    tone: "error",
    pulse: false,
  },
};

export function resolveVoiceMeta(state?: string) {
  const key = (state || "idle") as VoiceState;
  return VOICE_META[key] || VOICE_META.idle;
}

export function fmtDuration(sec?: number | null): string {
  if (sec === undefined || sec === null || !Number.isFinite(sec) || sec < 0) {
    return "0 с";
  }
  const s = Math.floor(sec);
  if (s < 60) return `${s} с`;
  const m = Math.floor(s / 60);
  const rem = s % 60;
  if (m < 60) return `${m} м ${rem} с`;
  const h = Math.floor(m / 60);
  return `${h} ч ${m % 60} м`;
}

export function formatElapsedTimer(iso?: string): string {
  if (!iso) return "0:00";
  const ts = Date.parse(iso);
  if (!Number.isFinite(ts)) return "0:00";
  const diff = Math.max(0, Math.floor((Date.now() - ts) / 1000));
  const m = Math.floor(diff / 60);
  const s = diff % 60;
  return `${m}:${String(s).padStart(2, "0")}`;
}

export function formatCountdown(iso?: string): string {
  if (!iso) return "—";
  const ts = Date.parse(iso);
  if (!Number.isFinite(ts)) return "—";
  const diff = Math.max(0, Math.floor((ts - Date.now()) / 1000));
  const m = Math.floor(diff / 60);
  const s = diff % 60;
  return `${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}`;
}

export function formatClock(iso?: string): string {
  if (!iso) return "—";
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return "—";
  return d.toLocaleTimeString("ru-RU", {
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
  });
}

export function formatLedSummary(panel: LedPanel | null): string {
  if (!panel) return "—";
  if (panel.source === "offline") return "Станция недоступна";
  if (!panel.on) return "Панель выключена";
  const parts = [
    panel.effect || "None",
    `${Math.round((panel.brightness ?? 0) * 100)}%`,
    `${Number(panel.led_speed ?? 1).toFixed(2)}×`,
  ];
  if (typeof panel.illuminance_lx === "number" && Number.isFinite(panel.illuminance_lx)) {
    parts.push(`${Math.round(panel.illuminance_lx)} лк`);
  }
  return parts.join(" · ");
}

export function rgbToHex(rgb?: [number, number, number]): string {
  if (!rgb || rgb.length < 3) return "#ffffff";
  const toByte = (v: number) =>
    Math.max(0, Math.min(255, Math.round((Number.isFinite(v) ? v : 0) * 255)))
      .toString(16)
      .padStart(2, "0");
  return `#${toByte(rgb[0])}${toByte(rgb[1])}${toByte(rgb[2])}`;
}

export function hexToRgb(hex: string): [number, number, number] {
  const clean = hex.replace(/^#/, "");
  if (clean.length !== 6) return [1, 1, 1];
  const r = parseInt(clean.slice(0, 2), 16) / 255;
  const g = parseInt(clean.slice(2, 4), 16) / 255;
  const b = parseInt(clean.slice(4, 6), 16) / 255;
  return [
    Number.isFinite(r) ? r : 1,
    Number.isFinite(g) ? g : 1,
    Number.isFinite(b) ? b : 1,
  ];
}

export function pluralSteps(n: number): string {
  const abs = Math.abs(n) % 100;
  const mod10 = abs % 10;
  if (abs > 10 && abs < 20) return `${n} шагов`;
  if (mod10 === 1) return `${n} шаг`;
  if (mod10 >= 2 && mod10 <= 4) return `${n} шага`;
  return `${n} шагов`;
}
