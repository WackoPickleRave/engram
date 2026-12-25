import { isEditableTarget } from "@/lib/ptt";

export type BrowserShortcutAction = "v" | "c" | "x" | "a" | "z" | "f";

export const RU_TO_LATIN_KEY: Record<string, BrowserShortcutAction> = {
  м: "v",
  с: "c",
  ч: "x",
  ф: "a",
  я: "z",
  а: "f",
};

const CODE_TO_ACTION: Record<string, BrowserShortcutAction> = {
  KeyV: "v",
  KeyC: "c",
  KeyX: "x",
  KeyA: "a",
  KeyZ: "z",
  KeyF: "f",
};

const LATIN_ACTIONS = new Set<string>(["v", "c", "x", "a", "z", "f"]);

export const SHORTCUT_KEYSYMS: Record<
  Exclude<BrowserShortcutAction, "v">,
  [number, string]
> = {
  c: [0x0063, "KeyC"],
  x: [0x0078, "KeyX"],
  a: [0x0061, "KeyA"],
  z: [0x007a, "KeyZ"],
  f: [0x0066, "KeyF"],
};

export type CtrlKeyCode = "ControlLeft" | "ControlRight";

export interface RemoteKeySender {
  sendKey: (keysym: number, code?: string | null, down?: boolean) => void;
}

/**
 * Send Ctrl+<key> over RFB without breaking chained Ctrl shortcuts on Windows/Linux.
 * When a physical Ctrl is already held on the remote side, avoid sending a synthetic
 * ControlLeft UP that would desync remote X11 from noVNC's _keyDownList.
 */
export function sendRemoteCtrlChord(
  rfb: RemoteKeySender,
  keysym: number,
  code: string,
  heldCtrl: ReadonlySet<CtrlKeyCode>
): void {
  const synthCtrl = heldCtrl.size === 0;
  // Re-assert ControlLeft DOWN when physically held so Windows noVNC's 100ms AltGr delay cannot drop Ctrl.
  if (synthCtrl || heldCtrl.has("ControlLeft")) {
    rfb.sendKey(0xffe3, "ControlLeft", true);
  }
  rfb.sendKey(keysym, code, true);
  rfb.sendKey(keysym, code, false);
  if (synthCtrl) {
    rfb.sendKey(0xffe3, "ControlLeft", false);
  }
}

export interface ShortcutKeyEvent {
  key?: string;
  code?: string;
  metaKey?: boolean;
  ctrlKey?: boolean;
  altKey?: boolean;
  shiftKey?: boolean;
  target?: EventTarget | null;
  getModifierState?: (key: string) => boolean;
}

export interface ShortcutClassification {
  action: BrowserShortcutAction;
  /** Only set for action === "v": use Clipboard API when available, else synchronous paste sink. */
  pasteMode?: "clipboard-api" | "sink";
}

export function isMacPlatform(platform?: string): boolean {
  const value =
    platform ??
    (typeof navigator !== "undefined" ? navigator.platform || "" : "");
  return value.toLowerCase().includes("mac");
}

export function canUseClipboardReadText(
  nav: Pick<Navigator, "clipboard"> | undefined =
    typeof navigator !== "undefined" ? navigator : undefined
): boolean {
  return typeof nav?.clipboard?.readText === "function";
}

export function classifyBrowserShortcut(
  ev: ShortcutKeyEvent,
  opts: {
    isMac: boolean;
    canReadClipboard: boolean;
    activeElement?: EventTarget | null;
  }
): ShortcutClassification | null {
  if (isEditableTarget(ev.target) || isEditableTarget(opts.activeElement)) {
    return null;
  }
  if (ev.altKey || ev.shiftKey || ev.getModifierState?.("AltGraph")) {
    return null;
  }

  const primaryMod = opts.isMac
    ? Boolean(ev.metaKey && !ev.ctrlKey)
    : Boolean(ev.ctrlKey && !ev.metaKey);
  if (!primaryMod) return null;

  const lower = (ev.key || "").toLowerCase();
  let action: BrowserShortcutAction | undefined = RU_TO_LATIN_KEY[lower];
  if (!action && LATIN_ACTIONS.has(lower)) {
    action = lower as BrowserShortcutAction;
  }
  if (!action && ev.code && !/^[a-z]$/.test(lower)) {
    action = CODE_TO_ACTION[ev.code];
  }
  if (!action) return null;

  if (action === "v") {
    return {
      action,
      pasteMode: opts.canReadClipboard ? "clipboard-api" : "sink",
    };
  }
  return { action };
}

/**
 * Copy text to the local clipboard, falling back to a temporary textarea +
 * execCommand("copy") for non-secure LAN HTTP origins where navigator.clipboard
 * is unavailable or rejects.
 */
export async function copyTextWithFallback(text: string): Promise<boolean> {
  if (
    typeof navigator !== "undefined" &&
    typeof navigator.clipboard?.writeText === "function"
  ) {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch {
      // Fall through to legacy execCommand fallback
    }
  }

  if (typeof document === "undefined" || !document.body) {
    return false;
  }

  const prevFocused =
    document.activeElement && typeof (document.activeElement as HTMLElement).focus === "function"
      ? (document.activeElement as HTMLElement)
      : null;

  const ta = document.createElement("textarea");
  ta.value = text;
  ta.setAttribute("readonly", "");
  ta.style.position = "fixed";
  ta.style.left = "-9999px";
  ta.style.top = "0";
  ta.style.opacity = "0";
  document.body.appendChild(ta);

  try {
    ta.focus({ preventScroll: true });
    ta.select();
    ta.setSelectionRange(0, text.length);
    return typeof document.execCommand === "function" && document.execCommand("copy");
  } catch {
    return false;
  } finally {
    ta.remove();
    if (prevFocused && prevFocused !== ta && document.contains(prevFocused)) {
      try {
        prevFocused.focus({ preventScroll: true });
      } catch {
        // ignore focus restoration failure
      }
    }
  }
}
