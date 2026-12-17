import React from "react";
import { Badge, Button, Dialog, Metric, Screen, Select, Slider, Switch } from "@/andeus";
import { LedPreviewCanvas } from "@/components/LedBackground";
import type { EngramLedRendererInstance } from "@/hooks/useEngramCore";
import { hexToRgb, rgbToHex } from "@/lib/format";
import type { LedPanel } from "@/types/engram";

export function LightSettingsDialog({
  open,
  onClose,
  ledPanel,
  ledCmdStatus,
  isDemoActive,
  rendererRef,
  onSendLedPatch,
}: {
  open: boolean;
  onClose: () => void;
  ledPanel: LedPanel | null;
  ledCmdStatus: string;
  isDemoActive: boolean;
  rendererRef: React.MutableRefObject<EngramLedRendererInstance | null>;
  onSendLedPatch: (patch: Partial<LedPanel>, debounce?: boolean) => void;
}) {
  if (!open) return null;

  const source = ledPanel?.source || "offline";
  const isLocked = isDemoActive || source === "offline" || source === "demo";

  const syncTone =
    source === "demo"
      ? "accent"
      : ledPanel?.synced && source === "live"
        ? "positive"
        : source === "mock"
          ? "ink"
          : "negative";

  const syncLabel =
    source === "demo"
      ? "Демо-режим"
      : ledPanel?.synced && source === "live"
        ? "Live синхронизация"
        : source === "mock"
          ? "Mock"
          : "Офлайн";

  const lockReason =
    isDemoActive || source === "demo"
      ? "Управление заблокировано в демо-режиме (?demo=degraded)."
      : source === "offline"
        ? "Станция не подключена по ESPHome Native API."
        : null;

  const rgbSupportedList = window.EngramLedRenderer?.RGB_SUPPORTED_EFFECTS || [
    "None",
    "Radar",
    "Ripple",
    "Rain",
    "Waves",
    "Spiral",
    "Heartbeat",
  ];
  const currentEffect = ledPanel?.effect || "None";
  const rgbSupported = rgbSupportedList.includes(currentEffect);
  const hexColor = rgbToHex(ledPanel?.rgb);
  const brightnessPct = Math.round((ledPanel?.brightness ?? 0.75) * 100);
  const speed = ledPanel?.led_speed ?? 1;
  const speedMin = ledPanel?.led_speed_min ?? 0.25;
  const speedMax = ledPanel?.led_speed_max ?? 4;
  const speedStep = ledPanel?.led_speed_step ?? 0.05;

  const effects =
    ledPanel?.available_effects && ledPanel.available_effects.length > 0
      ? ledPanel.available_effects
      : ["None", "Radar", "Ripple", "Rain", "Waves", "Spiral", "Heartbeat", "Matrix", "Plasma"];

  const musicVizList =
    ledPanel?.available_music_visualizations &&
    ledPanel.available_music_visualizations.length > 0
      ? ledPanel.available_music_visualizations
      : ["None"];

  return (
    <Dialog
      open={open}
      onClose={onClose}
      title="88-LED ПАНЕЛЬ СТАНЦИИ 2"
      width={560}
      actions={
        <div className="flex w-full items-center justify-between gap-2">
          <span className="text-xs text-[var(--text-3)]" aria-live="polite">
            {ledCmdStatus || "Синхронизация состояния, фаза может немного отличаться"}
          </span>
          <Button variant="primary" size="m" onClick={onClose}>
            Готово
          </Button>
        </div>
      }
    >
      <div className="max-h-[72vh] w-full space-y-4 overflow-y-auto pr-1">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <Badge tone={syncTone} led>
            {syncLabel}
          </Badge>
          <div className="flex items-center gap-4">
            <Switch
              label="Питание"
              checked={Boolean(ledPanel?.on)}
              disabled={isLocked}
              onChange={(on) => onSendLedPatch({ on }, false)}
            />
            <Switch
              label="Голос"
              checked={Boolean(ledPanel?.voice_indication)}
              disabled={isLocked}
              onChange={(voice_indication) =>
                onSendLedPatch({ voice_indication }, false)
              }
            />
          </div>
        </div>

        {lockReason && (
          <div
            className="rounded-[6px] border px-3 py-2 text-xs"
            style={{
              background: "var(--negative-tint)",
              borderColor: "var(--negative)",
              color: "var(--negative)",
            }}
          >
            {lockReason}
          </div>
        )}

        <Screen width="100%" padding={0}>
          <div className="flex justify-center bg-[#050608] p-2.5">
            <LedPreviewCanvas
              rendererRef={rendererRef}
              width={750}
              height={600}
              className="aspect-[5/4] w-full max-w-[360px] rounded-none border-0 bg-[#050608] shadow-none"
            />
          </div>
        </Screen>

        <div className="grid grid-cols-2 gap-3">
          <Metric
            label="Освещённость"
            value={
              typeof ledPanel?.illuminance_lx === "number"
                ? `${Math.round(ledPanel.illuminance_lx)} лк`
                : "—"
            }
          />
          <Metric
            label="Микрофон"
            value={ledPanel ? (ledPanel.mic_muted ? "Выкл" : "Вкл") : "—"}
            tone={ledPanel?.mic_muted ? "negative" : "positive"}
          />
        </div>

        <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
          <Select
            label="Эффект"
            value={currentEffect}
            disabled={isLocked}
            options={effects}
            onChange={(e) => onSendLedPatch({ effect: e.target.value }, false)}
          />
          <Select
            label="Светомузыка"
            value={ledPanel?.music_visualization || "None"}
            disabled={isLocked}
            options={musicVizList}
            onChange={(e) =>
              onSendLedPatch({ music_visualization: e.target.value }, false)
            }
          />
        </div>

        <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
          <Slider
            label="Яркость"
            width="100%"
            min={0}
            max={100}
            step={1}
            value={brightnessPct}
            format={(v) => `${Math.round(v)}%`}
            onChange={(pct) => {
              if (!isLocked) onSendLedPatch({ brightness: pct / 100 }, true);
            }}
          />
          <Slider
            label="Скорость анимации"
            width="100%"
            min={speedMin}
            max={speedMax}
            step={speedStep}
            value={speed}
            format={(v) => `${Number(v).toFixed(2)}×`}
            onChange={(led_speed) => {
              if (!isLocked) onSendLedPatch({ led_speed }, true);
            }}
          />
        </div>

        <div className="flex flex-wrap items-center justify-between gap-3 rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] p-3">
          <div className="flex items-center gap-3">
            <input
              type="color"
              value={hexColor}
              disabled={isLocked || !rgbSupported}
              onChange={(e) => onSendLedPatch({ rgb: hexToRgb(e.target.value) }, true)}
              className="h-10 w-16 cursor-pointer rounded-[4px] border border-[var(--border-1)] bg-[var(--surface-paper)] p-1 disabled:cursor-not-allowed disabled:opacity-45"
            />
            <div>
              <div className="text-xs font-semibold text-[var(--text-1)]">
                Цвет (RGB) · <span className="tabular font-mono">{hexColor}</span>
              </div>
              <div className="text-[11px] text-[var(--text-3)]">
                {rgbSupported
                  ? "Применяется к статичной подсветке и эффектам."
                  : `Эффект «${currentEffect}» использует собственную палитру.`}
              </div>
            </div>
          </div>
        </div>
      </div>
    </Dialog>
  );
}
