import React, { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  Badge,
  Button,
  Dialog,
  Input,
  Metric,
  Screen,
  Segmented,
  Select,
  Slider,
  Switch,
} from "@/andeus";
import { LedPreviewCanvas } from "@/components/LedBackground";
import type { EngramLedRendererInstance } from "@/hooks/useEngramCore";
import type { ApiResult } from "@/lib/api";
import { hexToRgb, rgbToHex } from "@/lib/format";
import {
  buildCustomEffectTemplate,
  formatStepNumber,
  makeCopiedEffectId,
  makeUniqueEffectId,
  normalizeEffectVars,
  normalizeHexColor,
  resolvePaletteBounds,
  validateEffectId,
} from "@/lib/led-schema";
import type {
  LedCatalogResponse,
  LedEffectCatalogEntry,
  LedEffectDeleteResponse,
  LedEffectSaveResponse,
  LedEffectSchemaControl,
  LedEffectVars,
  LedEffectVarsResponse,
  LedEffectVarValue,
  LedPanel,
  LedPanelPatch,
} from "@/types/engram";

const FALLBACK_EFFECTS = [
  "None",
  "Radar",
  "Ripple",
  "Rain",
  "Waves",
  "Spiral",
  "Heartbeat",
  "Matrix",
  "Plasma",
];

const FALLBACK_RGB_EFFECTS = [
  "None",
  "Radar",
  "Ripple",
  "Rain",
  "Waves",
  "Spiral",
  "Heartbeat",
];

type DialogTab = "controls" | "script";

export function LightSettingsDialog({
  open,
  onClose,
  ledPanel,
  ledCmdStatus,
  isDemoActive,
  rendererRef,
  onSendLedPatch,
  onFetchLedCatalog,
  onUpdateLedEffectVars,
  onResetLedEffectVars,
  onSaveLedEffectSource,
  onDeleteLedEffect,
}: {
  open: boolean;
  onClose: () => void;
  ledPanel: LedPanel | null;
  ledCmdStatus: string;
  isDemoActive: boolean;
  rendererRef: React.MutableRefObject<EngramLedRendererInstance | null>;
  onSendLedPatch: (patch: LedPanelPatch, debounce?: boolean) => void;
  onFetchLedCatalog?: (includeSource?: boolean) => Promise<ApiResult<LedCatalogResponse>>;
  onUpdateLedEffectVars?: (
    effectId: string,
    vars: LedEffectVars
  ) => Promise<ApiResult<LedEffectVarsResponse>>;
  onResetLedEffectVars?: (effectId: string) => Promise<ApiResult<LedEffectVarsResponse>>;
  onSaveLedEffectSource?: (
    effectId: string,
    source: string
  ) => Promise<ApiResult<LedEffectSaveResponse>>;
  onDeleteLedEffect?: (effectId: string) => Promise<ApiResult<LedEffectDeleteResponse>>;
}) {
  const [activeTab, setActiveTab] = useState<DialogTab>("controls");
  const [catalog, setCatalog] = useState<LedCatalogResponse | null>(null);
  const [catalogLoading, setCatalogLoading] = useState(false);
  const [catalogFetchError, setCatalogFetchError] = useState<string | null>(null);
  const [varsBusy, setVarsBusy] = useState(false);
  const [varsError, setVarsError] = useState<string | null>(null);

  // Lightweight JS script editor state (no heavy editor bundle)
  const [editorMode, setEditorMode] = useState<"view" | "create">("view");
  const [draftId, setDraftId] = useState("");
  const [draftSource, setDraftSource] = useState("");
  const [scriptSaving, setScriptSaving] = useState(false);
  const [scriptDeleting, setScriptDeleting] = useState(false);
  const [confirmDeleteId, setConfirmDeleteId] = useState<string | null>(null);
  const [scriptError, setScriptError] = useState<string | null>(null);
  const [scriptNotice, setScriptNotice] = useState<string | null>(null);

  // Debounced PUT /api/station/led/effects/{id}/vars refs
  const varsTimerRef = useRef<number | null>(null);
  const varsPendingRef = useRef<{ effectId: string; patch: LedEffectVars } | null>(null);

  const clearPendingVarsFlush = useCallback(() => {
    if (varsTimerRef.current !== null) {
      window.clearTimeout(varsTimerRef.current);
      varsTimerRef.current = null;
    }
    varsPendingRef.current = null;
  }, []);

  const reloadCatalog = useCallback(async () => {
    if (!onFetchLedCatalog) return;
    setCatalogLoading(true);
    setCatalogFetchError(null);
    try {
      const res = await onFetchLedCatalog(true);
      if (res.ok && res.data) {
        setCatalog(res.data);
      } else {
        setCatalogFetchError(res.error || "Не удалось загрузить каталог LED-эффектов.");
      }
    } catch {
      setCatalogFetchError("Ошибка сети при загрузке каталога эффектов.");
    } finally {
      setCatalogLoading(false);
    }
  }, [onFetchLedCatalog]);

  useEffect(() => {
    if (!open) {
      clearPendingVarsFlush();
      setActiveTab("controls");
      setEditorMode("view");
      setConfirmDeleteId(null);
      setScriptError(null);
      setScriptNotice(null);
      setVarsError(null);
      return;
    }
    setScriptNotice(null);
    void reloadCatalog();
  }, [open, reloadCatalog, clearPendingVarsFlush]);

  useEffect(() => () => clearPendingVarsFlush(), [clearPendingVarsFlush]);

  const currentEffect = ledPanel?.effect || catalog?.runtime?.effect || "None";

  const catalogById = useMemo(() => {
    const map = new Map<string, LedEffectCatalogEntry>();
    for (const entry of catalog?.effects || []) {
      map.set(entry.id, entry);
    }
    return map;
  }, [catalog]);

  const selectedEntry = catalogById.get(currentEffect) || null;

  // Keep script editor synchronized with currently selected effect when in view/edit mode.
  // Preserve scriptNotice here so post-save and post-delete confirmation banners stay readable.
  useEffect(() => {
    if (!open || editorMode === "create") return;
    setDraftId(selectedEntry?.id || currentEffect);
    setDraftSource(selectedEntry?.source || "");
    setConfirmDeleteId(null);
    setScriptError(null);
  }, [open, editorMode, selectedEntry?.id, selectedEntry?.source, currentEffect]);

  if (!open) return null;

  const source = ledPanel?.source || "offline";
  const isLocked = isDemoActive || source === "offline" || source === "demo";

  const engineAvailable =
    catalog !== null ? catalog.engine_available : Boolean(ledPanel?.engine_available);
  const engineError = catalog?.last_error || ledPanel?.engine_error || null;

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

  const rgbSupportedList =
    window.EngramLedRenderer?.RGB_SUPPORTED_EFFECTS || FALLBACK_RGB_EFFECTS;
  const rgbSupported =
    rgbSupportedList.includes(currentEffect) || Boolean(selectedEntry && !selectedEntry.builtin);

  const hexColor = rgbToHex(ledPanel?.rgb);
  const brightnessPct = Math.round((ledPanel?.brightness ?? 0.75) * 100);
  const speed = ledPanel?.led_speed ?? 1;
  const speedMin = ledPanel?.led_speed_min ?? 0.25;
  const speedMax = ledPanel?.led_speed_max ?? 4;
  const speedStep = ledPanel?.led_speed_step ?? 0.05;

  const effectOptions = (() => {
    if (catalog && catalog.effects.length > 0) {
      return catalog.effects.map((entry) => ({
        value: entry.id,
        label:
          entry.meta?.name && entry.meta.name !== entry.id
            ? `${entry.meta.name} (${entry.id})`
            : entry.builtin
              ? entry.id
              : `${entry.id} ★`,
      }));
    }
    const rawList =
      ledPanel?.available_effects && ledPanel.available_effects.length > 0
        ? ledPanel.available_effects
        : FALLBACK_EFFECTS;
    return rawList.map((id) => ({ value: id, label: id }));
  })();

  const musicVizList =
    ledPanel?.available_music_visualizations &&
    ledPanel.available_music_visualizations.length > 0
      ? ledPanel.available_music_visualizations
      : ["None"];

  const schemaEntries = selectedEntry
    ? (Object.entries(selectedEntry.schema || {}) as Array<[string, LedEffectSchemaControl]>)
    : [];
  const normalizedVars = selectedEntry
    ? normalizeEffectVars(selectedEntry.schema || {}, selectedEntry.vars)
    : {};

  const applyCatalogEntryVars = (
    effectId: string,
    vars: LedEffectVars,
    hasOverride: boolean
  ) => {
    setCatalog((prev) => {
      if (!prev) return prev;
      return {
        ...prev,
        effects: prev.effects.map((e) =>
          e.id === effectId ? { ...e, vars, has_override: hasOverride } : e
        ),
      };
    });
  };

  const commitEffectVarsPatch = (
    effectId: string,
    key: string,
    value: LedEffectVarValue,
    debounce: boolean
  ) => {
    if (isLocked || !selectedEntry || selectedEntry.id !== effectId) return;
    setVarsError(null);

    const optimisticVars: LedEffectVars = { ...normalizedVars, [key]: value };
    applyCatalogEntryVars(effectId, optimisticVars, true);
    // 0 ms optimistic local preview
    window.EngramLedRenderer?.setActiveEffectVars?.(effectId, optimisticVars);

    if (!onUpdateLedEffectVars) return;

    const flush = async (targetId: string, patch: LedEffectVars) => {
      const res = await onUpdateLedEffectVars(targetId, patch);
      if (res.ok && res.data && res.data.ok !== false) {
        applyCatalogEntryVars(targetId, res.data.vars, res.data.has_override);
      } else {
        setVarsError(res.error || "Не удалось применить параметры эффекта.");
      }
    };

    if (!debounce) {
      if (varsTimerRef.current !== null) {
        window.clearTimeout(varsTimerRef.current);
        varsTimerRef.current = null;
      }
      const prevPatch =
        varsPendingRef.current && varsPendingRef.current.effectId === effectId
          ? varsPendingRef.current.patch
          : {};
      varsPendingRef.current = null;
      void flush(effectId, { ...prevPatch, [key]: value });
      return;
    }

    const mergedPatch: LedEffectVars =
      varsPendingRef.current && varsPendingRef.current.effectId === effectId
        ? { ...varsPendingRef.current.patch, [key]: value }
        : { [key]: value };
    varsPendingRef.current = { effectId, patch: mergedPatch };
    if (varsTimerRef.current !== null) {
      window.clearTimeout(varsTimerRef.current);
    }
    varsTimerRef.current = window.setTimeout(() => {
      varsTimerRef.current = null;
      const pending = varsPendingRef.current;
      varsPendingRef.current = null;
      if (pending) {
        void flush(pending.effectId, pending.patch);
      }
    }, 140);
  };

  const handleResetVars = async () => {
    if (isLocked || !selectedEntry || !onResetLedEffectVars || varsBusy) return;
    clearPendingVarsFlush();
    setVarsBusy(true);
    setVarsError(null);
    try {
      const res = await onResetLedEffectVars(selectedEntry.id);
      if (res.ok && res.data && res.data.ok !== false) {
        applyCatalogEntryVars(selectedEntry.id, res.data.vars, res.data.has_override);
      } else {
        setVarsError(res.error || "Не удалось сбросить параметры.");
      }
    } finally {
      setVarsBusy(false);
    }
  };

  const handleEffectChange = (nextEffect: string) => {
    clearPendingVarsFlush();
    setVarsError(null);
    setScriptNotice(null);
    if (editorMode === "create") {
      setEditorMode("view");
    }
    onSendLedPatch({ effect: nextEffect }, false);
  };

  const handleStartCreateNew = () => {
    const allIds = (catalog?.effects || []).map((e) => e.id);
    const defaultId = makeUniqueEffectId("custom", allIds);
    setEditorMode("create");
    setDraftId(defaultId);
    setDraftSource(buildCustomEffectTemplate(defaultId));
    setConfirmDeleteId(null);
    setScriptError(null);
    setScriptNotice(null);
    setActiveTab("script");
  };

  const handleCopyBuiltin = () => {
    if (!selectedEntry) return;
    const allIds = (catalog?.effects || []).map((e) => e.id);
    const nextId = makeCopiedEffectId(selectedEntry.id, allIds);
    setEditorMode("create");
    setDraftId(nextId);
    setDraftSource(selectedEntry.source || buildCustomEffectTemplate(nextId));
    setConfirmDeleteId(null);
    setScriptError(null);
    setScriptNotice(`Создана локальная копия «${selectedEntry.id}». Сохраните под новым ID.`);
    setActiveTab("script");
  };

  const handleCancelCreate = () => {
    setEditorMode("view");
    setDraftId(selectedEntry?.id || currentEffect);
    setDraftSource(selectedEntry?.source || "");
    setScriptError(null);
    setScriptNotice(null);
  };

  const trimmedDraftId = draftId.trim();
  const idValidationError =
    editorMode === "create" ? validateEffectId(trimmedDraftId) : null;
  const isBuiltinCollision =
    editorMode === "create" &&
    Boolean(catalogById.get(trimmedDraftId)?.builtin);
  const isReadOnlyEditor =
    editorMode === "view" && Boolean(selectedEntry?.builtin);

  const handleSaveScript = async () => {
    if (isLocked || !onSaveLedEffectSource || scriptSaving) return;
    setScriptError(null);
    setScriptNotice(null);

    const targetId = editorMode === "create" ? trimmedDraftId : selectedEntry?.id || "";
    const idErr = validateEffectId(targetId);
    if (idErr) {
      setScriptError(idErr);
      return;
    }
    if (catalogById.get(targetId)?.builtin) {
      setScriptError(`Эффект «${targetId}» встроенный — выберите другое имя или создайте копию.`);
      return;
    }
    if (!draftSource.trim()) {
      setScriptError("Исходный код скрипта не может быть пустым.");
      return;
    }

    setScriptSaving(true);
    try {
      const res = await onSaveLedEffectSource(targetId, draftSource);
      if (res.ok && res.data && res.data.ok !== false && res.data.effect) {
        const saved = res.data.effect;
        const wasCreating = editorMode === "create";
        setEditorMode("view");
        setDraftId(saved.id);
        setDraftSource(saved.source ?? draftSource);
        setScriptNotice(`Эффект «${saved.id}» сохранён и проверен на Станции.`);
        await reloadCatalog();
        if (wasCreating && currentEffect !== saved.id) {
          onSendLedPatch({ effect: saved.id }, false);
        }
      } else {
        setScriptError(res.error || res.data?.error || "Ошибка сохранения скрипта.");
      }
    } finally {
      setScriptSaving(false);
    }
  };

  const handleDeleteCustomEffect = async (effectId: string) => {
    if (isLocked || !onDeleteLedEffect || scriptDeleting) return;
    setScriptDeleting(true);
    setScriptError(null);
    setScriptNotice(null);
    try {
      const res = await onDeleteLedEffect(effectId);
      if (res.ok && res.data && res.data.ok !== false) {
        setConfirmDeleteId(null);
        setEditorMode("view");
        setScriptNotice(`Эффект «${effectId}» удалён.`);
        await reloadCatalog();
      } else {
        setScriptError(res.error || res.data?.error || "Не удалось удалить эффект.");
      }
    } finally {
      setScriptDeleting(false);
    }
  };

  return (
    <Dialog
      open={open}
      onClose={onClose}
      title="88-LED ПАНЕЛЬ СТАНЦИИ 2"
      width={600}
      actions={
        <div className="flex w-full items-center justify-between gap-2">
          <span className="truncate text-xs text-[var(--text-3)]" aria-live="polite">
            {ledCmdStatus || "Синхронизация состояния, фаза может немного отличаться"}
          </span>
          <Button variant="primary" size="m" onClick={onClose}>
            Готово
          </Button>
        </div>
      }
    >
      <div className="max-h-[76vh] w-full space-y-4 overflow-y-auto pr-1">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex flex-wrap items-center gap-2">
            <Badge tone={syncTone} led>
              {syncLabel}
            </Badge>
            {catalog && (
              <Badge tone={engineAvailable ? "positive" : "neutral"}>
                {engineAvailable ? "JS-движок" : "Базовый режим"}
              </Badge>
            )}
          </div>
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

        {engineError && (
          <div
            role="alert"
            className="rounded-[6px] border px-3 py-2 text-xs"
            style={{
              background: "var(--negative-tint)",
              borderColor: "var(--negative)",
              color: "var(--negative)",
            }}
          >
            <div className="font-semibold">Ошибка LED-движка</div>
            <div className="mt-0.5 break-words font-mono text-[11px]">{engineError}</div>
          </div>
        )}

        {!catalogLoading && catalog && !engineAvailable && !isDemoActive && (
          <div
            className="rounded-[6px] border px-3 py-2 text-xs"
            style={{
              background: "var(--surface-panel)",
              borderColor: "var(--border-hair)",
              color: "var(--text-2)",
            }}
          >
            Движок динамических эффектов недоступен — показаны базовые настройки панели.
          </div>
        )}

        {catalogFetchError && (
          <div className="rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] px-3 py-2 text-xs text-[var(--text-3)]">
            {catalogFetchError}
          </div>
        )}

        <Screen width="100%" padding={0}>
          <div className="flex justify-center bg-[#050608] p-2.5">
            <LedPreviewCanvas
              rendererRef={rendererRef}
              width={750}
              height={600}
              className="aspect-[5/4] w-full max-w-[340px] rounded-none border-0 bg-[#050608] shadow-none"
            />
          </div>
        </Screen>

        <div className="flex flex-wrap items-center justify-between gap-2">
          <Segmented
            size="s"
            value={activeTab}
            onChange={(val) => {
              setActiveTab(val as DialogTab);
              setScriptNotice(null);
            }}
            options={[
              { value: "controls", label: "Настройки" },
              {
                value: "script",
                label: "Скрипт JS",
                disabled: !engineAvailable && !catalogLoading,
                title: engineAvailable
                  ? "Просмотр и редактирование JS-кода эффектов"
                  : "Недоступно без движка динамических эффектов",
              },
            ]}
          />
          {selectedEntry?.meta?.description && activeTab === "controls" && (
            <span className="truncate text-[11px] text-[var(--text-3)]">
              {selectedEntry.meta.description}
            </span>
          )}
        </div>

        {activeTab === "controls" ? (
          <div className="space-y-4">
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
                options={effectOptions}
                onChange={(e) => handleEffectChange(e.target.value)}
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
                disabled={isLocked}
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
                disabled={isLocked}
                value={speed}
                format={(v) => `${Number(v).toFixed(2)}×`}
                onChange={(led_speed) => {
                  if (!isLocked) onSendLedPatch({ led_speed }, true);
                }}
              />
            </div>

            {engineAvailable && selectedEntry && schemaEntries.length > 0 && (
              <div className="space-y-3 rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] p-3">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="text-xs font-semibold text-[var(--text-1)]">
                    Параметры эффекта «{selectedEntry.meta?.name || selectedEntry.id}»
                  </div>
                  <Button
                    variant="secondary"
                    size="s"
                    disabled={isLocked || !selectedEntry.has_override || varsBusy}
                    onClick={() => void handleResetVars()}
                  >
                    Сбросить настройки
                  </Button>
                </div>

                {varsError && (
                  <div className="text-xs text-[var(--negative)]" role="alert">
                    {varsError}
                  </div>
                )}

                <div className="space-y-3">
                  {schemaEntries.map(([key, control]) => {
                    const label = control.label || key;
                    const value = normalizedVars[key];

                    if (control.type === "color") {
                      const hex = normalizeHexColor(value, control.default);
                      return (
                        <div
                          key={key}
                          className="flex items-center justify-between gap-3 rounded-[4px] border border-[var(--border-hair)] bg-[var(--surface-paper)] px-2.5 py-2"
                        >
                          <div className="min-w-0">
                            <div className="truncate text-xs font-medium text-[var(--text-1)]">
                              {label}
                            </div>
                            <div className="tabular font-mono text-[11px] text-[var(--text-3)]">
                              {hex}
                            </div>
                          </div>
                          <input
                            type="color"
                            aria-label={label}
                            value={hex}
                            disabled={isLocked}
                            onChange={(e) =>
                              commitEffectVarsPatch(
                                selectedEntry.id,
                                key,
                                e.target.value.toLowerCase(),
                                true
                              )
                            }
                            className="h-8 w-14 shrink-0 cursor-pointer rounded-[4px] border border-[var(--border-1)] bg-[var(--surface-paper)] p-0.5 disabled:cursor-not-allowed disabled:opacity-45"
                          />
                        </div>
                      );
                    }

                    if (control.type === "palette") {
                      const { minStops, maxStops } = resolvePaletteBounds(control);
                      const stops = Array.isArray(value) ? value : control.default;
                      const canAdd = stops.length < maxStops;
                      const canRemove = stops.length > minStops;
                      return (
                        <div
                          key={key}
                          className="space-y-2 rounded-[4px] border border-[var(--border-hair)] bg-[var(--surface-paper)] p-2.5"
                        >
                          <div className="flex items-center justify-between gap-2">
                            <span className="text-xs font-medium text-[var(--text-1)]">
                              {label}
                            </span>
                            <Button
                              variant="ghost"
                              size="s"
                              disabled={isLocked || !canAdd}
                              onClick={() => {
                                const last = stops[stops.length - 1] || "#ffffff";
                                commitEffectVarsPatch(
                                  selectedEntry.id,
                                  key,
                                  [...stops, last],
                                  false
                                );
                              }}
                            >
                              + Цвет
                            </Button>
                          </div>
                          <div className="flex flex-wrap gap-2">
                            {stops.map((stopHex, idx) => {
                              const safeHex = normalizeHexColor(stopHex, "#ffffff");
                              return (
                                <div
                                  key={`${key}-${idx}`}
                                  className="flex items-center gap-1.5 rounded-[4px] border border-[var(--border-hair)] bg-[var(--surface-panel)] px-1.5 py-1"
                                >
                                  <input
                                    type="color"
                                    aria-label={`${label} #${idx + 1}`}
                                    value={safeHex}
                                    disabled={isLocked}
                                    onChange={(e) => {
                                      const next = stops.slice();
                                      next[idx] = e.target.value.toLowerCase();
                                      commitEffectVarsPatch(selectedEntry.id, key, next, true);
                                    }}
                                    className="h-6 w-8 cursor-pointer rounded-[3px] border border-[var(--border-1)] bg-[var(--surface-paper)] p-0.5 disabled:cursor-not-allowed disabled:opacity-45"
                                  />
                                  <span className="tabular font-mono text-[11px] text-[var(--text-2)]">
                                    {safeHex}
                                  </span>
                                  {canRemove && (
                                    <button
                                      type="button"
                                      disabled={isLocked}
                                      aria-label={`Удалить цвет ${idx + 1} из ${label}`}
                                      onClick={() => {
                                        const next = stops.filter((_, j) => j !== idx);
                                        commitEffectVarsPatch(selectedEntry.id, key, next, false);
                                      }}
                                      className="px-1 text-xs text-[var(--text-3)] hover:text-[var(--negative)] disabled:opacity-40"
                                    >
                                      ×
                                    </button>
                                  )}
                                </div>
                              );
                            })}
                          </div>
                        </div>
                      );
                    }

                    if (control.type === "number") {
                      const numVal =
                        typeof value === "number" && Number.isFinite(value)
                          ? value
                          : control.default;
                      return (
                        <div key={key}>
                          <Slider
                            label={label}
                            width="100%"
                            min={control.min}
                            max={control.max}
                            step={control.step}
                            disabled={isLocked}
                            value={numVal}
                            format={(v) => formatStepNumber(v, control.step)}
                            onChange={(nextVal) => {
                              if (!isLocked) {
                                commitEffectVarsPatch(selectedEntry.id, key, nextVal, true);
                              }
                            }}
                          />
                        </div>
                      );
                    }

                    if (control.type === "boolean") {
                      return (
                        <div
                          key={key}
                          className="flex items-center justify-between rounded-[4px] border border-[var(--border-hair)] bg-[var(--surface-paper)] px-2.5 py-2"
                        >
                          <Switch
                            label={label}
                            checked={Boolean(value)}
                            disabled={isLocked}
                            onChange={(checked) =>
                              commitEffectVarsPatch(selectedEntry.id, key, checked, false)
                            }
                          />
                        </div>
                      );
                    }

                    return null;
                  })}
                </div>
              </div>
            )}

            <div className="flex flex-wrap items-center justify-between gap-3 rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] p-3">
              <div className="flex items-center gap-3">
                <input
                  type="color"
                  aria-label="Цвет панели RGB"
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
        ) : (
          <div className="space-y-3">
            {!engineAvailable ? (
              <div className="rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] p-3 text-xs text-[var(--text-2)]">
                Редактор пользовательских скриптов доступен только при активном движке динамических LED-эффектов.
              </div>
            ) : (
              <>
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="flex flex-wrap items-center gap-2">
                    {editorMode === "create" ? (
                      <Badge tone="accent">Новый эффект</Badge>
                    ) : selectedEntry ? (
                      <>
                        <Badge tone={selectedEntry.builtin ? "neutral" : "positive"}>
                          {selectedEntry.builtin ? "Встроенный (только чтение)" : "Пользовательский"}
                        </Badge>
                        <span className="font-mono text-xs text-[var(--text-2)]">
                          {selectedEntry.id}
                        </span>
                      </>
                    ) : null}
                  </div>
                  <div className="flex flex-wrap items-center gap-2">
                    {editorMode === "create" ? (
                      <Button
                        variant="ghost"
                        size="s"
                        disabled={scriptSaving}
                        onClick={handleCancelCreate}
                      >
                        Отмена
                      </Button>
                    ) : (
                      <>
                        {selectedEntry?.builtin && (
                          <Button
                            variant="secondary"
                            size="s"
                            disabled={isLocked}
                            onClick={handleCopyBuiltin}
                          >
                            Создать копию
                          </Button>
                        )}
                        <Button
                          variant="secondary"
                          size="s"
                          disabled={isLocked}
                          onClick={handleStartCreateNew}
                        >
                          + Новый эффект
                        </Button>
                      </>
                    )}
                  </div>
                </div>

                {editorMode === "view" && (
                  <Select
                    label="Эффект для просмотра / правки"
                    value={currentEffect}
                    disabled={isLocked}
                    options={effectOptions}
                    onChange={(e) => handleEffectChange(e.target.value)}
                  />
                )}

                {editorMode === "create" && (
                  <Input
                    label="Идентификатор эффекта (ID)"
                    value={draftId}
                    onChange={(val) => {
                      setDraftId(val);
                      setScriptError(null);
                    }}
                    placeholder="например, aurora_glow"
                    disabled={isLocked || scriptSaving}
                    error={
                      idValidationError ||
                      (isBuiltinCollision
                        ? `Имя «${trimmedDraftId}» занято встроенным эффектом.`
                        : undefined)
                    }
                    hint="1–32 символа: латиница A-Z, цифры 0-9, «_» и «-»."
                  />
                )}

                <div>
                  <label
                    htmlFor="led-script-editor"
                    className="andeus-label flex items-center justify-between"
                  >
                    <span>JS-скрипт эффекта</span>
                    <span className="font-mono text-[10px] font-normal normal-case text-[var(--text-3)]">
                      render(ctx, vars, state, LEDS, out)
                    </span>
                  </label>
                  <textarea
                    id="led-script-editor"
                    value={draftSource}
                    readOnly={isReadOnlyEditor}
                    disabled={isLocked || scriptSaving}
                    onChange={(e) => {
                      setDraftSource(e.target.value);
                      setScriptError(null);
                    }}
                    rows={13}
                    spellCheck={false}
                    autoCapitalize="off"
                    autoCorrect="off"
                    aria-invalid={Boolean(scriptError)}
                    className="andeus-field resize-y font-mono text-xs leading-relaxed"
                    style={{ fontFamily: "var(--font-mono, ui-monospace, monospace)" }}
                  />
                </div>

                {scriptError && (
                  <div
                    role="alert"
                    className="rounded-[6px] border px-3 py-2 text-xs"
                    style={{
                      background: "var(--negative-tint)",
                      borderColor: "var(--negative)",
                      color: "var(--negative)",
                    }}
                  >
                    <div className="font-semibold">Ошибка скрипта</div>
                    <pre className="mt-1 whitespace-pre-wrap break-words font-mono text-[11px]">
                      {scriptError}
                    </pre>
                  </div>
                )}

                {scriptNotice && !scriptError && (
                  <div
                    role="status"
                    aria-live="polite"
                    className="rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] px-3 py-2 text-xs text-[var(--text-2)]"
                  >
                    {scriptNotice}
                  </div>
                )}

                <div className="flex flex-wrap items-center justify-between gap-2 pt-1">
                  <div>
                    {editorMode === "view" && selectedEntry && !selectedEntry.builtin && (
                      confirmDeleteId === selectedEntry.id ? (
                        <div className="flex items-center gap-2">
                          <Button
                            variant="ink"
                            size="s"
                            disabled={isLocked || scriptDeleting}
                            onClick={() => void handleDeleteCustomEffect(selectedEntry.id)}
                          >
                            {scriptDeleting ? "Удаление…" : "Подтвердить удаление"}
                          </Button>
                          <Button
                            variant="ghost"
                            size="s"
                            disabled={scriptDeleting}
                            onClick={() => setConfirmDeleteId(null)}
                          >
                            Отмена
                          </Button>
                        </div>
                      ) : (
                        <Button
                          variant="ghost"
                          size="s"
                          disabled={isLocked || scriptSaving}
                          onClick={() => setConfirmDeleteId(selectedEntry.id)}
                        >
                          Удалить
                        </Button>
                      )
                    )}
                  </div>

                  {!isReadOnlyEditor && (
                    <Button
                      variant="primary"
                      size="m"
                      disabled={
                        isLocked ||
                        scriptSaving ||
                        Boolean(idValidationError) ||
                        isBuiltinCollision ||
                        !draftSource.trim()
                      }
                      onClick={() => void handleSaveScript()}
                    >
                      {scriptSaving ? "Сохранение…" : "Сохранить"}
                    </Button>
                  )}
                </div>
              </>
            )}
          </div>
        )}
      </div>
    </Dialog>
  );
}
