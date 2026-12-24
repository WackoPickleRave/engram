import { describe, expect, it } from "vitest";
import {
  KEYBOARD_HOLD_SOURCE,
  MOUSE_FALLBACK_HOLD_SOURCE,
  addHoldSource,
  clearHoldSources,
  evaluatePttSpaceKeyDown,
  isEditableTarget,
  isSpaceKey,
  pointerHoldSource,
  removeHoldSource,
  removeHoldSourcesMatching,
  shouldReleasePttSpaceKeyUp,
  touchHoldSource,
} from "@/lib/ptt";

describe("PTT multi-source hold state", () => {
  it("tracks simultaneous hold sources and stops only when the last source releases", () => {
    const sources = new Set<string>();
    const pointer1 = pointerHoldSource(1);

    expect(addHoldSource(sources, KEYBOARD_HOLD_SOURCE)).toEqual({
      started: true,
      active: true,
    });
    expect(addHoldSource(sources, pointer1)).toEqual({
      started: false,
      active: true,
    });
    expect(sources.size).toBe(2);

    // Releasing keyboard keeps pointer hold active
    expect(removeHoldSource(sources, KEYBOARD_HOLD_SOURCE)).toEqual({
      stopped: false,
      active: true,
    });
    expect(sources.has(pointer1)).toBe(true);

    // Releasing the final source triggers stop
    expect(removeHoldSource(sources, pointer1)).toEqual({
      stopped: true,
      active: false,
    });
    expect(sources.size).toBe(0);

    // Extra release on empty set is a safe no-op
    expect(removeHoldSource(sources, pointer1)).toEqual({
      stopped: false,
      active: false,
    });
  });

  it("does not double-trigger start on duplicate source adds", () => {
    const sources = new Set<string>();
    expect(addHoldSource(sources, KEYBOARD_HOLD_SOURCE)).toEqual({
      started: true,
      active: true,
    });
    expect(addHoldSource(sources, KEYBOARD_HOLD_SOURCE)).toEqual({
      started: false,
      active: true,
    });
    expect(sources.size).toBe(1);
  });

  it("removes only matching sources via removeHoldSourcesMatching", () => {
    const sources = new Set<string>([
      KEYBOARD_HOLD_SOURCE,
      touchHoldSource(0),
      touchHoldSource(1),
      pointerHoldSource(5),
    ]);

    expect(
      removeHoldSourcesMatching(sources, (id) => id.startsWith("touch:"))
    ).toEqual({
      stopped: false,
      active: true,
    });
    expect(Array.from(sources)).toEqual([KEYBOARD_HOLD_SOURCE, "pointer:5"]);

    expect(
      removeHoldSourcesMatching(
        sources,
        (id) => id === KEYBOARD_HOLD_SOURCE || id === "pointer:5"
      )
    ).toEqual({
      stopped: true,
      active: false,
    });
    expect(sources.size).toBe(0);

    // Matching against empty set never reports stopped
    expect(removeHoldSourcesMatching(sources, () => true)).toEqual({
      stopped: false,
      active: false,
    });
  });

  it("clears all hold sources and reports whether stop should occur", () => {
    const sources = new Set<string>([
      KEYBOARD_HOLD_SOURCE,
      MOUSE_FALLBACK_HOLD_SOURCE,
    ]);

    expect(clearHoldSources(sources)).toEqual({ stopped: true });
    expect(sources.size).toBe(0);

    expect(clearHoldSources(sources)).toEqual({ stopped: false });
  });
});

describe("PTT Space key & editable target guards", () => {
  it("recognizes all Space key encodings and rejects other keys", () => {
    expect(isSpaceKey({ code: "Space" })).toBe(true);
    expect(isSpaceKey({ key: " " })).toBe(true);
    expect(isSpaceKey({ key: "Spacebar" })).toBe(true);
    expect(isSpaceKey({ code: "Enter", key: "Enter" })).toBe(false);
    expect(isSpaceKey({ code: "KeyA", key: "a" })).toBe(false);
  });

  it("detects editable targets including inputs, textareas, selects, contentEditable, role=textbox, and nested descendants", () => {
    const makeEl = (props: {
      nodeType?: number;
      tagName?: string;
      isContentEditable?: boolean;
      attrs?: Record<string, string | null>;
      closestMatch?: boolean;
      parentElement?: unknown;
    }): EventTarget =>
      ({
        nodeType: props.nodeType ?? 1,
        tagName: props.tagName ?? "DIV",
        isContentEditable: props.isContentEditable ?? false,
        parentElement: props.parentElement ?? null,
        getAttribute: (name: string) => props.attrs?.[name] ?? null,
        closest: () => (props.closestMatch ? {} : null),
      }) as unknown as EventTarget;

    expect(isEditableTarget(null)).toBe(false);
    expect(isEditableTarget(undefined)).toBe(false);
    expect(isEditableTarget(makeEl({ tagName: "BUTTON" }))).toBe(false);
    expect(isEditableTarget(makeEl({ tagName: "DIV" }))).toBe(false);

    expect(isEditableTarget(makeEl({ tagName: "INPUT" }))).toBe(true);
    expect(isEditableTarget(makeEl({ tagName: "TEXTAREA" }))).toBe(true);
    expect(isEditableTarget(makeEl({ tagName: "SELECT" }))).toBe(true);
    expect(
      isEditableTarget(makeEl({ tagName: "DIV", isContentEditable: true }))
    ).toBe(true);
    expect(
      isEditableTarget(makeEl({ tagName: "DIV", attrs: { contenteditable: "" } }))
    ).toBe(true);
    expect(
      isEditableTarget(
        makeEl({ tagName: "DIV", attrs: { contenteditable: "true" } })
      )
    ).toBe(true);
    expect(
      isEditableTarget(
        makeEl({ tagName: "DIV", attrs: { contenteditable: "plaintext-only" } })
      )
    ).toBe(true);
    expect(
      isEditableTarget(makeEl({ tagName: "DIV", attrs: { role: "textbox" } }))
    ).toBe(true);
    expect(
      isEditableTarget(makeEl({ tagName: "SPAN", closestMatch: true }))
    ).toBe(true);

    // Text node (nodeType 3) inside an editable parentElement
    const textInsideInput = makeEl({
      nodeType: 3,
      parentElement: makeEl({ tagName: "INPUT" }),
    });
    expect(isEditableTarget(textInsideInput)).toBe(true);
  });

  it("evaluates keydown guards for closed panel, modifiers, editable targets, and auto-repeat", () => {
    const plainDiv = {
      nodeType: 1,
      tagName: "DIV",
      isContentEditable: false,
      getAttribute: () => null,
      closest: () => null,
    } as unknown as EventTarget;

    const editableTargets: EventTarget[] = [
      { nodeType: 1, tagName: "INPUT" },
      { nodeType: 1, tagName: "TEXTAREA" },
      { nodeType: 1, tagName: "SELECT" },
      { nodeType: 1, tagName: "DIV", isContentEditable: true },
      {
        nodeType: 1,
        tagName: "DIV",
        getAttribute: (n: string) => (n === "role" ? "textbox" : null),
      },
    ].map((t) => t as unknown as EventTarget);

    // Closed panel
    expect(
      evaluatePttSpaceKeyDown({ code: "Space", key: " ", target: plainDiv }, false)
    ).toBe("ignore");

    // Non-space key
    expect(
      evaluatePttSpaceKeyDown({ code: "KeyK", key: "k", target: plainDiv }, true)
    ).toBe("ignore");

    // Modifier keys
    expect(
      evaluatePttSpaceKeyDown(
        { code: "Space", key: " ", altKey: true, target: plainDiv },
        true
      )
    ).toBe("ignore");
    expect(
      evaluatePttSpaceKeyDown(
        { code: "Space", key: " ", ctrlKey: true, target: plainDiv },
        true
      )
    ).toBe("ignore");
    expect(
      evaluatePttSpaceKeyDown(
        { code: "Space", key: " ", metaKey: true, target: plainDiv },
        true
      )
    ).toBe("ignore");

    // Editable targets
    for (const target of editableTargets) {
      expect(
        evaluatePttSpaceKeyDown({ code: "Space", key: " ", target }, true)
      ).toBe("ignore");
    }

    // Auto-repeat does not re-trigger start, but still prevents default scroll
    expect(
      evaluatePttSpaceKeyDown(
        { code: "Space", key: " ", repeat: true, target: plainDiv },
        true
      )
    ).toBe("ignore-prevent");

    // Normal open-panel Space starts PTT
    expect(
      evaluatePttSpaceKeyDown(
        { code: "Space", key: " ", repeat: false, target: plainDiv },
        true
      )
    ).toBe("start");
  });

  it("releases held keyboard source on keyup even if focus moved into an editable field", () => {
    const plainDiv = {
      nodeType: 1,
      tagName: "DIV",
      isContentEditable: false,
      getAttribute: () => null,
      closest: () => null,
    } as unknown as EventTarget;
    const inputEl = {
      nodeType: 1,
      tagName: "INPUT",
    } as unknown as EventTarget;

    // Non-space keyup
    expect(
      shouldReleasePttSpaceKeyUp(
        { code: "Enter", key: "Enter", target: plainDiv },
        true,
        true
      )
    ).toEqual({ release: false, preventDefault: false });

    // Held keyboard source + focus moved to <input> -> MUST still release, without preventing default
    expect(
      shouldReleasePttSpaceKeyUp(
        { code: "Space", key: " ", target: inputEl },
        true,
        true
      )
    ).toEqual({ release: true, preventDefault: false });

    // Held keyboard source + non-editable target while open -> release + preventDefault
    expect(
      shouldReleasePttSpaceKeyUp(
        { code: "Space", key: " ", target: plainDiv },
        true,
        true
      )
    ).toEqual({ release: true, preventDefault: true });

    // Not held + open + non-editable -> preventDefault only
    expect(
      shouldReleasePttSpaceKeyUp(
        { code: "Space", key: " ", target: plainDiv },
        true,
        false
      )
    ).toEqual({ release: false, preventDefault: true });

    // Not held + editable or closed -> neither
    expect(
      shouldReleasePttSpaceKeyUp(
        { code: "Space", key: " ", target: inputEl },
        true,
        false
      )
    ).toEqual({ release: false, preventDefault: false });
    expect(
      shouldReleasePttSpaceKeyUp(
        { code: "Space", key: " ", target: plainDiv },
        false,
        false
      )
    ).toEqual({ release: false, preventDefault: false });
  });
});
