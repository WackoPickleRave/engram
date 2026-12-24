import React, { useEffect, useRef } from "react";
import { Badge, Button, Icon } from "@/andeus";
import type { WebVoiceStatus } from "@/hooks/useWebVoiceChat";
import {
  evaluatePttSpaceKeyDown,
  isEditableTarget,
  isSpaceKey,
  KEYBOARD_HOLD_SOURCE,
  MOUSE_FALLBACK_HOLD_SOURCE,
  pointerHoldSource,
  shouldReleasePttSpaceKeyUp,
  touchHoldSource,
} from "@/lib/ptt";

export interface VoiceCallPanelProps {
  open?: boolean;
  status: WebVoiceStatus;
  isPttPressed: boolean;
  isTransmitting: boolean;
  error: string;
  onClearError: () => void;
  onClose: () => void;
  onPressPtt: (sourceId: string) => void;
  onReleasePtt: (sourceId: string) => void;
  onReleasePttMatching: (predicate: (sourceId: string) => boolean) => void;
  onCancelPttHold: () => void;
  isPttSourceHeld: (sourceId: string) => boolean;
}

function resolveStatusMeta(
  status: WebVoiceStatus,
  isPttPressed: boolean,
  isTransmitting: boolean
): {
  label: string;
  badge: string | null;
  dotColor: string;
  pulse: boolean;
} {
  if (isTransmitting) {
    return {
      label: "Передача… Говорите",
      badge: "В ЭФИРЕ",
      dotColor: "var(--negative)",
      pulse: true,
    };
  }
  if (isPttPressed) {
    return {
      label: "Включение микрофона…",
      badge: null,
      dotColor: "var(--signal-orange)",
      pulse: true,
    };
  }
  switch (status) {
    case "connecting":
      return {
        label: "Подключение…",
        badge: null,
        dotColor: "var(--signal-orange)",
        pulse: true,
      };
    case "thinking":
      return {
        label: "Думаю…",
        badge: null,
        dotColor: "var(--signal-orange)",
        pulse: true,
      };
    case "speaking":
      return {
        label: "Отвечаю…",
        badge: null,
        dotColor: "var(--positive)",
        pulse: true,
      };
    default:
      return {
        label: "Ожидание",
        badge: null,
        dotColor: "var(--text-3)",
        pulse: false,
      };
  }
}

export function VoiceCallPanel({
  open = true,
  status,
  isPttPressed,
  isTransmitting,
  error,
  onClearError,
  onClose,
  onPressPtt,
  onReleasePtt,
  onReleasePttMatching,
  onCancelPttHold,
  isPttSourceHeld,
}: VoiceCallPanelProps) {
  const panelRef = useRef<HTMLDivElement | null>(null);
  const mousePointerIdsRef = useRef<Set<string>>(new Set());
  const lastPointerDownAtRef = useRef(0);

  // Move focus to the panel on open so Space works immediately without scrolling.
  useEffect(() => {
    if (!open) return;
    panelRef.current?.focus({ preventScroll: true });
  }, [open]);

  // Global keyboard, pointer/touch release, focus-loss, visibility, and unmount guards.
  // Attached strictly while the inline PTT panel is open.
  useEffect(() => {
    if (!open) return;

    const hasOpenModalDialog = () =>
      typeof document !== "undefined" &&
      Boolean(document.querySelector('[role="dialog"][aria-modal="true"]'));

    const handleKeyDown = (ev: KeyboardEvent) => {
      if (hasOpenModalDialog()) return;
      if (ev.key === "Escape" && !isEditableTarget(ev.target)) {
        ev.preventDefault();
        ev.stopPropagation();
        onClose();
        return;
      }
      const decision = evaluatePttSpaceKeyDown(ev, true);
      if (decision === "ignore") return;
      ev.preventDefault();
      ev.stopPropagation();
      if (decision === "start") {
        onPressPtt(KEYBOARD_HOLD_SOURCE);
      }
    };

    const handleKeyUp = (ev: KeyboardEvent) => {
      const keyboardHeld = isPttSourceHeld(KEYBOARD_HOLD_SOURCE);
      if (!keyboardHeld && hasOpenModalDialog()) return;
      const { release, preventDefault } = shouldReleasePttSpaceKeyUp(
        ev,
        true,
        keyboardHeld
      );
      if (preventDefault) {
        ev.preventDefault();
      }
      if (release) {
        if (preventDefault) {
          ev.stopPropagation();
        }
        onReleasePtt(KEYBOARD_HOLD_SOURCE);
      }
    };

    const handleWindowPointerUp = (ev: PointerEvent) => {
      const id = pointerHoldSource(ev.pointerId);
      mousePointerIdsRef.current.delete(id);
      onReleasePtt(id);
    };

    const handleWindowPointerCancel = (ev: PointerEvent) => {
      const id = pointerHoldSource(ev.pointerId);
      mousePointerIdsRef.current.delete(id);
      onReleasePtt(id);
    };

    const handleWindowMouseUp = () => {
      const mouseIds = new Set(mousePointerIdsRef.current);
      mousePointerIdsRef.current.clear();
      onReleasePttMatching(
        (id) => id === MOUSE_FALLBACK_HOLD_SOURCE || mouseIds.has(id)
      );
    };

    const handleWindowTouchEnd = (ev: TouchEvent) => {
      for (let i = 0; i < ev.changedTouches.length; i++) {
        onReleasePtt(touchHoldSource(ev.changedTouches[i].identifier));
      }
    };

    const handleWindowTouchCancel = () => {
      onReleasePttMatching(
        (id) =>
          id.startsWith("touch:") ||
          (id.startsWith("pointer:") && !mousePointerIdsRef.current.has(id))
      );
    };

    const handleWindowBlur = () => {
      mousePointerIdsRef.current.clear();
      onCancelPttHold();
    };

    const handleVisibilityChange = () => {
      if (document.hidden || document.visibilityState === "hidden") {
        mousePointerIdsRef.current.clear();
        onCancelPttHold();
      }
    };

    window.addEventListener("keydown", handleKeyDown, { capture: true });
    window.addEventListener("keyup", handleKeyUp, { capture: true });
    window.addEventListener("pointerup", handleWindowPointerUp);
    window.addEventListener("pointercancel", handleWindowPointerCancel);
    window.addEventListener("mouseup", handleWindowMouseUp);
    window.addEventListener("touchend", handleWindowTouchEnd);
    window.addEventListener("touchcancel", handleWindowTouchCancel);
    window.addEventListener("blur", handleWindowBlur);
    document.addEventListener("visibilitychange", handleVisibilityChange);

    return () => {
      window.removeEventListener("keydown", handleKeyDown, { capture: true });
      window.removeEventListener("keyup", handleKeyUp, { capture: true });
      window.removeEventListener("pointerup", handleWindowPointerUp);
      window.removeEventListener("pointercancel", handleWindowPointerCancel);
      window.removeEventListener("mouseup", handleWindowMouseUp);
      window.removeEventListener("touchend", handleWindowTouchEnd);
      window.removeEventListener("touchcancel", handleWindowTouchCancel);
      window.removeEventListener("blur", handleWindowBlur);
      document.removeEventListener("visibilitychange", handleVisibilityChange);
      mousePointerIdsRef.current.clear();
      onCancelPttHold();
    };
  }, [
    isPttSourceHeld,
    onCancelPttHold,
    onClose,
    onPressPtt,
    onReleasePtt,
    onReleasePttMatching,
    open,
  ]);

  if (!open) return null;

  const meta = resolveStatusMeta(status, isPttPressed, isTransmitting);

  const handlePttPointerDown = (e: React.PointerEvent<HTMLButtonElement>) => {
    if (e.pointerType === "mouse" && e.button !== 0) return;
    e.preventDefault();
    lastPointerDownAtRef.current = Date.now();
    try {
      e.currentTarget.setPointerCapture?.(e.pointerId);
    } catch {
      // ignore if capture is unsupported or rejected
    }
    const id = pointerHoldSource(e.pointerId);
    if (!e.pointerType || e.pointerType === "mouse") {
      mousePointerIdsRef.current.add(id);
    }
    onPressPtt(id);
  };

  const handlePttPointerRelease = (e: React.PointerEvent<HTMLButtonElement>) => {
    const id = pointerHoldSource(e.pointerId);
    mousePointerIdsRef.current.delete(id);
    try {
      if (e.currentTarget.hasPointerCapture?.(e.pointerId)) {
        e.currentTarget.releasePointerCapture(e.pointerId);
      }
    } catch {
      // ignore
    }
    onReleasePtt(id);
  };

  const handlePttMouseDown = (e: React.MouseEvent<HTMLButtonElement>) => {
    if (e.button !== 0) return;
    if (
      mousePointerIdsRef.current.size > 0 ||
      Date.now() - lastPointerDownAtRef.current < 50
    ) {
      return;
    }
    e.preventDefault();
    onPressPtt(MOUSE_FALLBACK_HOLD_SOURCE);
  };

  const handlePttTouchStart = (e: React.TouchEvent<HTMLButtonElement>) => {
    // Passive touch listener: never call e.preventDefault(); touch-action: none handles scroll lock.
    if (Date.now() - lastPointerDownAtRef.current < 50) return;
    for (let i = 0; i < e.changedTouches.length; i++) {
      onPressPtt(touchHoldSource(e.changedTouches[i].identifier));
    }
  };

  return (
    <div
      ref={panelRef}
      tabIndex={-1}
      role="region"
      aria-label="Голосовой режим"
      className="space-y-2 rounded-[6px] border p-2.5 outline-none transition-colors"
      style={{
        background: isTransmitting ? "var(--accent-tint)" : "var(--surface-panel)",
        borderColor:
          isTransmitting || isPttPressed ? "var(--signal-orange)" : "var(--border-ink)",
      }}
    >
      {/* Top status & actions row */}
      <div className="flex items-center justify-between gap-2">
        <div className="flex min-w-0 items-center gap-2" aria-live="polite">
          <span className="relative flex h-2.5 w-2.5 shrink-0" aria-hidden="true">
            {meta.pulse && (
              <span
                className="absolute inline-flex h-full w-full animate-ping rounded-full opacity-75"
                style={{ background: meta.dotColor }}
              />
            )}
            <span
              className="relative inline-flex h-2.5 w-2.5 rounded-full"
              style={{ background: meta.dotColor }}
            />
          </span>
          <span className="truncate text-xs font-semibold text-[var(--text-1)]">
            {meta.label}
          </span>
          {meta.badge && (
            <Badge tone="negative" led>
              {meta.badge}
            </Badge>
          )}
        </div>

        <div className="flex shrink-0 items-center gap-1.5">
          <Button type="button" variant="ink" size="s" onClick={onClose}>
            Завершить
          </Button>
        </div>
      </div>

      {/* Inline error banner */}
      {error && (
        <div
          role="alert"
          className="flex items-center justify-between gap-2 rounded-[5px] border px-2.5 py-1.5 text-xs font-medium"
          style={{
            background: "var(--negative-tint)",
            borderColor: "var(--negative)",
            color: "var(--negative)",
          }}
        >
          <span className="min-w-0 break-words">{error}</span>
          <button
            type="button"
            onClick={onClearError}
            className="shrink-0 cursor-pointer text-[11px] underline opacity-85 hover:opacity-100"
          >
            Скрыть
          </button>
        </div>
      )}

      {/* Full-width Push-to-Talk button */}
      <button
        type="button"
        aria-pressed={isPttPressed}
        draggable={false}
        onPointerDown={handlePttPointerDown}
        onPointerUp={handlePttPointerRelease}
        onPointerCancel={handlePttPointerRelease}
        onLostPointerCapture={handlePttPointerRelease}
        onMouseDown={handlePttMouseDown}
        onTouchStart={handlePttTouchStart}
        onContextMenu={(e) => e.preventDefault()}
        onDragStart={(e) => e.preventDefault()}
        onKeyDown={(e) => {
          if (isSpaceKey(e)) e.preventDefault();
        }}
        onKeyUp={(e) => {
          if (isSpaceKey(e)) e.preventDefault();
        }}
        onClick={(e) => e.preventDefault()}
        className="flex min-h-[48px] w-full cursor-pointer touch-none select-none items-center justify-center gap-2 rounded-[6px] border px-3.5 py-2.5 text-sm font-semibold transition-all focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-[var(--signal-orange)] sm:min-h-[52px]"
        style={{
          touchAction: "none",
          userSelect: "none",
          WebkitUserSelect: "none",
          WebkitTouchCallout: "none",
          background: isTransmitting
            ? "var(--signal-orange)"
            : isPttPressed
              ? "var(--accent-tint)"
              : "var(--surface-raised)",
          borderColor:
            isTransmitting || isPttPressed
              ? "var(--signal-orange)"
              : "var(--border-ink)",
          color: isTransmitting ? "#ffffff" : "var(--text-1)",
          boxShadow:
            isTransmitting || isPttPressed
              ? "var(--shadow-control-press)"
              : "var(--shadow-control)",
        }}
      >
        {isTransmitting ? (
          <span
            className="h-2.5 w-2.5 animate-pulse rounded-full bg-white"
            aria-hidden="true"
          />
        ) : (
          <Icon
            name="mic"
            size={16}
            color={isPttPressed ? "var(--signal-orange)" : "currentColor"}
          />
        )}
        <span>Удерживайте, чтобы говорить</span>
      </button>

      <div className="text-center text-[11px] text-[var(--text-3)]">
        Можно удерживать пробел
      </div>
    </div>
  );
}
