// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  canUseClipboardReadText,
  classifyBrowserShortcut,
  copyTextWithFallback,
  isMacPlatform,
  sendRemoteCtrlChord,
} from "@/lib/browserClipboard";

describe("copyTextWithFallback", () => {
  const originalClipboard = Object.getOwnPropertyDescriptor(navigator, "clipboard");
  const originalExecCommand = Object.getOwnPropertyDescriptor(document, "execCommand");

  afterEach(() => {
    if (originalClipboard) {
      Object.defineProperty(navigator, "clipboard", originalClipboard);
    } else {
      delete (navigator as unknown as Record<string, unknown>).clipboard;
    }
    if (originalExecCommand) {
      Object.defineProperty(document, "execCommand", originalExecCommand);
    } else {
      delete (document as unknown as Record<string, unknown>).execCommand;
    }
    document.body.innerHTML = "";
    vi.restoreAllMocks();
  });

  it("uses navigator.clipboard.writeText when available", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: { writeText },
    });

    const ok = await copyTextWithFallback("Привет 🚀");
    expect(ok).toBe(true);
    expect(writeText).toHaveBeenCalledWith("Привет 🚀");
  });

  it("falls back to temporary textarea + execCommand('copy') when navigator.clipboard is missing", async () => {
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: undefined,
    });
    const hostBtn = document.createElement("button");
    document.body.appendChild(hostBtn);
    hostBtn.focus();

    let copiedValue = "";
    const execCommand = vi.fn((cmd: string) => {
      if (cmd === "copy") {
        const active = document.activeElement as HTMLTextAreaElement | null;
        copiedValue = active?.value ?? "";
        return true;
      }
      return false;
    });
    Object.defineProperty(document, "execCommand", {
      configurable: true,
      writable: true,
      value: execCommand,
    });

    const ok = await copyTextWithFallback("LAN HTTP текст 🚀");
    expect(ok).toBe(true);
    expect(execCommand).toHaveBeenCalledWith("copy");
    expect(copiedValue).toBe("LAN HTTP текст 🚀");
    expect(document.querySelectorAll("textarea")).toHaveLength(0);
    expect(document.activeElement).toBe(hostBtn);
  });

  it("falls back to execCommand('copy') when navigator.clipboard.writeText rejects", async () => {
    const writeText = vi.fn().mockRejectedValue(new DOMException("Denied", "NotAllowedError"));
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: { writeText },
    });
    const execCommand = vi.fn().mockReturnValue(true);
    Object.defineProperty(document, "execCommand", {
      configurable: true,
      writable: true,
      value: execCommand,
    });

    const ok = await copyTextWithFallback("fallback text");
    expect(ok).toBe(true);
    expect(writeText).toHaveBeenCalledWith("fallback text");
    expect(execCommand).toHaveBeenCalledWith("copy");
    expect(document.querySelectorAll("textarea")).toHaveLength(0);
  });

  it("returns false and cleans up when both Clipboard API and execCommand fail", async () => {
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: undefined,
    });
    Object.defineProperty(document, "execCommand", {
      configurable: true,
      writable: true,
      value: vi.fn().mockReturnValue(false),
    });

    const ok = await copyTextWithFallback("cannot copy");
    expect(ok).toBe(false);
    expect(document.querySelectorAll("textarea")).toHaveLength(0);
  });
});

describe("classifyBrowserShortcut", () => {
  const canvas = document.createElement("canvas");

  it("classifies macOS Cmd+V/C/X/A/Z/F and selects pasteMode by clipboard API availability", () => {
    expect(
      classifyBrowserShortcut(
        { metaKey: true, key: "v", code: "KeyV", target: canvas },
        { isMac: true, canReadClipboard: true, activeElement: canvas }
      )
    ).toEqual({ action: "v", pasteMode: "clipboard-api" });

    expect(
      classifyBrowserShortcut(
        { metaKey: true, key: "v", code: "KeyV", target: canvas },
        { isMac: true, canReadClipboard: false, activeElement: canvas }
      )
    ).toEqual({ action: "v", pasteMode: "sink" });

    for (const [key, code, expected] of [
      ["c", "KeyC", "c"],
      ["x", "KeyX", "x"],
      ["a", "KeyA", "a"],
      ["z", "KeyZ", "z"],
      ["f", "KeyF", "f"],
    ] as const) {
      expect(
        classifyBrowserShortcut(
          { metaKey: true, key, code, target: canvas },
          { isMac: true, canReadClipboard: true, activeElement: canvas }
        )
      ).toEqual({ action: expected });
    }
  });

  it("classifies Windows/Linux Ctrl+V/C/X/A/Z/F and selects synchronous paste sink on LAN HTTP", () => {
    expect(
      classifyBrowserShortcut(
        { ctrlKey: true, key: "v", code: "KeyV", target: canvas },
        { isMac: false, canReadClipboard: false, activeElement: canvas }
      )
    ).toEqual({ action: "v", pasteMode: "sink" });

    for (const [key, code, expected] of [
      ["c", "KeyC", "c"],
      ["x", "KeyX", "x"],
      ["a", "KeyA", "a"],
      ["z", "KeyZ", "z"],
      ["f", "KeyF", "f"],
    ] as const) {
      expect(
        classifyBrowserShortcut(
          { ctrlKey: true, key, code, target: canvas },
          { isMac: false, canReadClipboard: true, activeElement: canvas }
        )
      ).toEqual({ action: expected });
    }
  });

  it("maps Russian Cyrillic layout shortcuts via both RU_TO_LATIN_KEY and e.code on all platforms", () => {
    const ruCases = [
      ["м", "KeyV", "v"],
      ["с", "KeyC", "c"],
      ["ч", "KeyX", "x"],
      ["ф", "KeyA", "a"],
      ["я", "KeyZ", "z"],
      ["а", "KeyF", "f"],
    ] as const;

    for (const [ruKey, code, expected] of ruCases) {
      // Windows/Linux Cyrillic with code
      expect(
        classifyBrowserShortcut(
          { ctrlKey: true, key: ruKey, code, target: canvas },
          { isMac: false, canReadClipboard: false, activeElement: canvas }
        )
      ).toEqual(expected === "v" ? { action: "v", pasteMode: "sink" } : { action: expected });

      // macOS Cyrillic without code (RU_TO_LATIN_KEY fallback)
      expect(
        classifyBrowserShortcut(
          { metaKey: true, key: ruKey.toUpperCase(), target: canvas },
          { isMac: true, canReadClipboard: true, activeElement: canvas }
        )
      ).toEqual(
        expected === "v" ? { action: "v", pasteMode: "clipboard-api" } : { action: expected }
      );

      // Non-Latin layout mapped purely via physical e.code
      expect(
        classifyBrowserShortcut(
          { ctrlKey: true, key: "Unidentified", code, target: canvas },
          { isMac: false, canReadClipboard: true, activeElement: canvas }
        )
      ).toEqual(
        expected === "v" ? { action: "v", pasteMode: "clipboard-api" } : { action: expected }
      );
    }
  });

  it("ignores AltGr, Shift combos, wrong platform modifiers, editable inputs, and unrelated keys", () => {
    // AltGr on Windows (ctrlKey + altKey)
    expect(
      classifyBrowserShortcut(
        { ctrlKey: true, altKey: true, key: "c", code: "KeyC", target: canvas },
        { isMac: false, canReadClipboard: true, activeElement: canvas }
      )
    ).toBeNull();

    // AltGraph modifier state
    expect(
      classifyBrowserShortcut(
        {
          ctrlKey: true,
          key: "c",
          code: "KeyC",
          target: canvas,
          getModifierState: (m) => m === "AltGraph",
        },
        { isMac: false, canReadClipboard: true, activeElement: canvas }
      )
    ).toBeNull();

    // Shift+Ctrl+C (DevTools)
    expect(
      classifyBrowserShortcut(
        { ctrlKey: true, shiftKey: true, key: "C", code: "KeyC", target: canvas },
        { isMac: false, canReadClipboard: true, activeElement: canvas }
      )
    ).toBeNull();

    // Wrong platform modifier (Ctrl+C on macOS, Meta+C on Linux/Windows)
    expect(
      classifyBrowserShortcut(
        { ctrlKey: true, key: "c", code: "KeyC", target: canvas },
        { isMac: true, canReadClipboard: true, activeElement: canvas }
      )
    ).toBeNull();
    expect(
      classifyBrowserShortcut(
        { metaKey: true, key: "c", code: "KeyC", target: canvas },
        { isMac: false, canReadClipboard: true, activeElement: canvas }
      )
    ).toBeNull();

    // Editable inputs / drawer textarea
    const textarea = document.createElement("textarea");
    const input = document.createElement("input");
    expect(
      classifyBrowserShortcut(
        { ctrlKey: true, key: "v", code: "KeyV", target: textarea },
        { isMac: false, canReadClipboard: false, activeElement: textarea }
      )
    ).toBeNull();
    expect(
      classifyBrowserShortcut(
        { metaKey: true, key: "c", code: "KeyC", target: input },
        { isMac: true, canReadClipboard: true, activeElement: input }
      )
    ).toBeNull();

    // Unrelated key
    expect(
      classifyBrowserShortcut(
        { ctrlKey: true, key: "r", code: "KeyR", target: canvas },
        { isMac: false, canReadClipboard: true, activeElement: canvas }
      )
    ).toBeNull();

    // Non-QWERTY Latin layout (e.g. AZERTY/Dvorak): do not hijack logical Latin 'q' on physical KeyA
    expect(
      classifyBrowserShortcut(
        { ctrlKey: true, key: "q", code: "KeyA", target: canvas },
        { isMac: false, canReadClipboard: true, activeElement: canvas }
      )
    ).toBeNull();

    // Both Ctrl and Meta pressed simultaneously
    expect(
      classifyBrowserShortcut(
        { ctrlKey: true, metaKey: true, key: "c", code: "KeyC", target: canvas },
        { isMac: true, canReadClipboard: true, activeElement: canvas }
      )
    ).toBeNull();

    // Editable activeElement blocks shortcut even when ev.target is non-editable
    expect(
      classifyBrowserShortcut(
        { ctrlKey: true, key: "v", code: "KeyV", target: canvas },
        { isMac: false, canReadClipboard: false, activeElement: textarea }
      )
    ).toBeNull();
  });

  it("detects macOS platform and Clipboard.readText availability accurately", () => {
    expect(isMacPlatform("MacIntel")).toBe(true);
    expect(isMacPlatform("Linux x86_64")).toBe(false);
    expect(isMacPlatform("Win32")).toBe(false);

    expect(canUseClipboardReadText({ clipboard: undefined } as unknown as Navigator)).toBe(false);
    expect(
      canUseClipboardReadText({
        clipboard: { writeText: vi.fn() },
      } as unknown as Navigator)
    ).toBe(false);
    expect(
      canUseClipboardReadText({
        clipboard: { readText: vi.fn() },
      } as unknown as Navigator)
    ).toBe(true);
  });
});

describe("sendRemoteCtrlChord", () => {
  it("wraps key in ControlLeft down/up when no physical Ctrl is held (macOS, drawer, sink, or post-release)", () => {
    const sendKey = vi.fn();
    sendRemoteCtrlChord({ sendKey }, 0x007a, "KeyZ", new Set());
    expect(sendKey.mock.calls).toEqual([
      [0xffe3, "ControlLeft", true],
      [0x007a, "KeyZ", true],
      [0x007a, "KeyZ", false],
      [0xffe3, "ControlLeft", false],
    ]);
  });

  it("keeps ControlLeft held without synthetic release for chained shortcuts on Windows/Linux", () => {
    const sendKey = vi.fn();
    sendRemoteCtrlChord({ sendKey }, 0x007a, "KeyZ", new Set(["ControlLeft"]));
    expect(sendKey.mock.calls).toEqual([
      [0xffe3, "ControlLeft", true],
      [0x007a, "KeyZ", true],
      [0x007a, "KeyZ", false],
    ]);
  });

  it("sends only the target key when ControlRight is physically held", () => {
    const sendKey = vi.fn();
    sendRemoteCtrlChord({ sendKey }, 0x0076, "KeyV", new Set(["ControlRight"]));
    expect(sendKey.mock.calls).toEqual([
      [0x0076, "KeyV", true],
      [0x0076, "KeyV", false],
    ]);
  });
});
