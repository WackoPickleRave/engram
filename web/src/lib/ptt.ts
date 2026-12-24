export const KEYBOARD_HOLD_SOURCE = "keyboard";
export const MOUSE_FALLBACK_HOLD_SOURCE = "mouse";

export function pointerHoldSource(pointerId: number): string {
  return `pointer:${pointerId}`;
}

export function touchHoldSource(touchId: number): string {
  return `touch:${touchId}`;
}

export function addHoldSource(
  sources: Set<string>,
  sourceId: string
): { started: boolean; active: boolean } {
  const wasEmpty = sources.size === 0;
  sources.add(sourceId);
  return { started: wasEmpty && sources.size > 0, active: sources.size > 0 };
}

export function removeHoldSource(
  sources: Set<string>,
  sourceId: string
): { stopped: boolean; active: boolean } {
  const wasNonEmpty = sources.size > 0;
  sources.delete(sourceId);
  return { stopped: wasNonEmpty && sources.size === 0, active: sources.size > 0 };
}

export function removeHoldSourcesMatching(
  sources: Set<string>,
  predicate: (sourceId: string) => boolean
): { stopped: boolean; active: boolean } {
  const wasNonEmpty = sources.size > 0;
  for (const id of Array.from(sources)) {
    if (predicate(id)) {
      sources.delete(id);
    }
  }
  return { stopped: wasNonEmpty && sources.size === 0, active: sources.size > 0 };
}

export function clearHoldSources(sources: Set<string>): { stopped: boolean } {
  const wasNonEmpty = sources.size > 0;
  sources.clear();
  return { stopped: wasNonEmpty };
}

export interface KeyLikeEvent {
  code?: string;
  key?: string;
  repeat?: boolean;
  altKey?: boolean;
  ctrlKey?: boolean;
  metaKey?: boolean;
  target?: EventTarget | null;
}

export function isSpaceKey(ev: Pick<KeyLikeEvent, "code" | "key">): boolean {
  return ev.code === "Space" || ev.key === " " || ev.key === "Spacebar";
}

interface ElementLike {
  nodeType?: number;
  tagName?: string;
  isContentEditable?: boolean;
  parentElement?: ElementLike | null;
  getAttribute?: (name: string) => string | null;
  closest?: (selector: string) => unknown;
}

const EDITABLE_SELECTOR =
  'input, textarea, select, [contenteditable=""], [contenteditable="true"], [contenteditable="plaintext-only"], [role="textbox"]';

export function isEditableTarget(target: EventTarget | null | undefined): boolean {
  if (!target || typeof target !== "object") return false;
  const node = target as ElementLike;
  const el: ElementLike | null =
    node.nodeType === 1 ? node : node.parentElement ?? null;
  if (!el) return false;

  const tag = (el.tagName || "").toUpperCase();
  if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") {
    return true;
  }
  if (el.isContentEditable === true) {
    return true;
  }
  const ce = el.getAttribute?.("contenteditable");
  if (ce === "" || ce === "true" || ce === "plaintext-only") {
    return true;
  }
  if (el.getAttribute?.("role") === "textbox") {
    return true;
  }
  if (typeof el.closest === "function" && el.closest(EDITABLE_SELECTOR)) {
    return true;
  }
  return false;
}

export type PttSpaceKeyDownDecision = "start" | "ignore-prevent" | "ignore";

export function evaluatePttSpaceKeyDown(
  ev: KeyLikeEvent,
  isCallOpen: boolean
): PttSpaceKeyDownDecision {
  if (!isCallOpen) return "ignore";
  if (!isSpaceKey(ev)) return "ignore";
  if (ev.altKey || ev.ctrlKey || ev.metaKey) return "ignore";
  if (isEditableTarget(ev.target)) return "ignore";
  if (ev.repeat) return "ignore-prevent";
  return "start";
}

export function shouldReleasePttSpaceKeyUp(
  ev: Pick<KeyLikeEvent, "code" | "key" | "target">,
  isCallOpen: boolean,
  isKeyboardHeld: boolean
): { release: boolean; preventDefault: boolean } {
  if (!isSpaceKey(ev)) {
    return { release: false, preventDefault: false };
  }
  const editable = isEditableTarget(ev.target);
  if (isKeyboardHeld) {
    return { release: true, preventDefault: isCallOpen && !editable };
  }
  if (isCallOpen && !editable) {
    return { release: false, preventDefault: true };
  }
  return { release: false, preventDefault: false };
}
