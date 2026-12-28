// @vitest-environment jsdom
import React, { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, describe, expect, it, vi } from "vitest";
import "@/lib/led-renderer.js";
import { LightSettingsDialog } from "@/components/LightSettingsDialog";
import type { EngramLedRendererInstance } from "@/hooks/useEngramCore";
import type { LedCatalogResponse, LedPanel } from "@/types/engram";

(globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;

const BASE_PANEL: LedPanel = {
  source: "live",
  synced: true,
  on: true,
  voice_indication: true,
  brightness: 0.8,
  led_speed: 1.0,
  rgb: [1, 1, 1],
  effect: "Fire",
  available_effects: ["None", "Matrix", "Fire"],
  music_visualization: "None",
  available_music_visualizations: ["None"],
  engine_available: true,
};

const FIRE_CATALOG: LedCatalogResponse = {
  ok: true,
  engine_available: true,
  runtime: {
    version: 1,
    on: true,
    effect: "Fire",
    rgb: [1, 1, 1],
    led_speed: 1.0,
  },
  last_error: null,
  available_effects: ["None", "Matrix", "Fire"],
  effects: [
    {
      id: "Fire",
      builtin: true,
      meta: { name: "Fire", description: "Rising flame simulation" },
      schema: {
        palette: {
          type: "palette",
          label: "Fire Palette",
          default: ["#000000", "#ff6a00", "#fff4b0"],
        },
        cooling: {
          type: "number",
          label: "Cooling",
          min: 0.05,
          max: 0.8,
          step: 0.02,
          default: 0.28,
        },
        include_logo: {
          type: "boolean",
          label: "Include Logo",
          default: true,
        },
      },
      vars: {
        palette: ["#000000", "#0088ff", "#ffffff"],
        cooling: 0.4,
        include_logo: true,
      },
      has_override: true,
      source: "({ meta: { name: 'Fire', description: '' }, schema: {}, render() {} })",
    },
  ],
};

let mountedRoot: ReturnType<typeof createRoot> | null = null;
let mountedContainer: HTMLDivElement | null = null;

function mountDialog(node: React.ReactElement) {
  mountedContainer = document.createElement("div");
  document.body.appendChild(mountedContainer);
  mountedRoot = createRoot(mountedContainer);
  act(() => {
    mountedRoot!.render(node);
  });
  return mountedContainer;
}

afterEach(() => {
  if (mountedRoot) {
    act(() => {
      mountedRoot!.unmount();
    });
    mountedRoot = null;
  }
  if (mountedContainer) {
    mountedContainer.remove();
    mountedContainer = null;
  }
  window.EngramLedRenderer?.clearCatalogEffects?.();
});

async function flushMicrotasks() {
  await act(async () => {
    await Promise.resolve();
    await Promise.resolve();
  });
}

describe("LightSettingsDialog dynamic schema controls & script editor", () => {
  it("loads catalog on open, renders schema controls, and resets overrides", async () => {
    const rendererRef = { current: null as EngramLedRendererInstance | null };
    const onFetchLedCatalog = vi.fn().mockResolvedValue({
      ok: true,
      status: 200,
      unauthorized: false,
      data: FIRE_CATALOG,
    });
    const onResetLedEffectVars = vi.fn().mockResolvedValue({
      ok: true,
      status: 200,
      unauthorized: false,
      data: {
        ok: true,
        id: "Fire",
        vars: {
          palette: ["#000000", "#ff6a00", "#fff4b0"],
          cooling: 0.28,
          include_logo: true,
        },
        has_override: false,
      },
    });

    const container = mountDialog(
      <LightSettingsDialog
        open
        onClose={vi.fn()}
        ledPanel={BASE_PANEL}
        ledCmdStatus=""
        isDemoActive={false}
        rendererRef={rendererRef}
        onSendLedPatch={vi.fn()}
        onFetchLedCatalog={onFetchLedCatalog}
        onResetLedEffectVars={onResetLedEffectVars}
      />
    );

    await flushMicrotasks();

    expect(onFetchLedCatalog).toHaveBeenCalledWith(true);
    expect(container.textContent).toContain("Параметры эффекта «Fire»");
    expect(container.textContent).toContain("Fire Palette");
    expect(container.textContent).toContain("Cooling");
    expect(container.textContent).toContain("Include Logo");

    const resetBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Сбросить настройки")
    );
    expect(resetBtn).toBeDefined();
    expect(resetBtn!.disabled).toBe(false);

    act(() => {
      resetBtn!.click();
    });
    await flushMicrotasks();

    expect(onResetLedEffectVars).toHaveBeenCalledWith("Fire");
  });

  it("handles engine_available: false gracefully while surfacing last_error", async () => {
    const rendererRef = { current: null as EngramLedRendererInstance | null };
    const onFetchLedCatalog = vi.fn().mockResolvedValue({
      ok: true,
      status: 200,
      unauthorized: false,
      data: {
        ok: true,
        engine_available: false,
        runtime: null,
        last_error: "connection refused",
        available_effects: ["None", "Matrix"],
        effects: [],
      } satisfies LedCatalogResponse,
    });

    const container = mountDialog(
      <LightSettingsDialog
        open
        onClose={vi.fn()}
        ledPanel={{ ...BASE_PANEL, effect: "None", engine_available: false }}
        ledCmdStatus=""
        isDemoActive={false}
        rendererRef={rendererRef}
        onSendLedPatch={vi.fn()}
        onFetchLedCatalog={onFetchLedCatalog}
      />
    );

    await flushMicrotasks();

    expect(container.textContent).toContain("Движок динамических эффектов недоступен");
    expect(container.textContent).toContain("connection refused");
    expect(container.textContent).toContain("Яркость");
  });

  it("supports built-in read-only copy and surfaces server 400 JS errors on save", async () => {
    const rendererRef = { current: null as EngramLedRendererInstance | null };
    const onFetchLedCatalog = vi.fn().mockResolvedValue({
      ok: true,
      status: 200,
      unauthorized: false,
      data: FIRE_CATALOG,
    });
    const onSaveLedEffectSource = vi.fn().mockResolvedValue({
      ok: false,
      status: 400,
      unauthorized: false,
      data: { ok: false, error: "SyntaxError: unexpected token (line 4)" },
      error: "SyntaxError: unexpected token (line 4)",
    });

    const container = mountDialog(
      <LightSettingsDialog
        open
        onClose={vi.fn()}
        ledPanel={BASE_PANEL}
        ledCmdStatus=""
        isDemoActive={false}
        rendererRef={rendererRef}
        onSendLedPatch={vi.fn()}
        onFetchLedCatalog={onFetchLedCatalog}
        onSaveLedEffectSource={onSaveLedEffectSource}
      />
    );

    await flushMicrotasks();

    const scriptTabBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Скрипт JS")
    );
    expect(scriptTabBtn).toBeDefined();
    act(() => {
      scriptTabBtn!.click();
    });

    const textarea = container.querySelector("textarea#led-script-editor") as HTMLTextAreaElement;
    expect(textarea).not.toBeNull();
    expect(textarea.readOnly).toBe(true);

    const copyBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Создать копию")
    );
    expect(copyBtn).toBeDefined();
    act(() => {
      copyBtn!.click();
    });

    const editableTextarea = container.querySelector(
      "textarea#led-script-editor"
    ) as HTMLTextAreaElement;
    expect(editableTextarea.readOnly).toBe(false);

    const saveBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.trim() === "Сохранить"
    );
    expect(saveBtn).toBeDefined();
    act(() => {
      saveBtn!.click();
    });
    await flushMicrotasks();

    expect(onSaveLedEffectSource).toHaveBeenCalledWith("Fire_copy", FIRE_CATALOG.effects[0].source);
    expect(container.textContent).toContain("SyntaxError: unexpected token (line 4)");
  });

  it("generates non-colliding custom_2 ID and preserves scriptNotice after save and delete", async () => {
    const rendererRef = { current: null as EngramLedRendererInstance | null };
    const customEntry = {
      id: "custom",
      builtin: false,
      meta: { name: "custom", description: "Existing custom" },
      schema: {},
      vars: {},
      has_override: false,
      source: "({ meta: { name: 'custom', description: '' }, schema: {}, render() {} })",
    };

    let currentCatalog: LedCatalogResponse = {
      ...FIRE_CATALOG,
      available_effects: ["None", "Fire", "custom"],
      effects: [...FIRE_CATALOG.effects, customEntry],
    };

    const onFetchLedCatalog = vi.fn().mockImplementation(async () => ({
      ok: true,
      status: 200,
      unauthorized: false,
      data: currentCatalog,
    }));

    const onSaveLedEffectSource = vi.fn().mockImplementation(async (id: string, source: string) => {
      const savedEntry = {
        id,
        builtin: false,
        meta: { name: id, description: "" },
        schema: {},
        vars: {},
        has_override: false,
        source,
      };
      currentCatalog = {
        ...currentCatalog,
        available_effects: [...currentCatalog.available_effects, id],
        effects: [...currentCatalog.effects, savedEntry],
      };
      return {
        ok: true,
        status: 200,
        unauthorized: false,
        data: { ok: true, effect: savedEntry },
      };
    });

    const onDeleteLedEffect = vi.fn().mockImplementation(async (id: string) => {
      currentCatalog = {
        ...currentCatalog,
        available_effects: currentCatalog.available_effects.filter((x) => x !== id),
        effects: currentCatalog.effects.filter((e) => e.id !== id),
      };
      return {
        ok: true,
        status: 200,
        unauthorized: false,
        data: { ok: true, id },
      };
    });

    const onSendLedPatch = vi.fn();

    function Wrapper() {
      const [effect, setEffect] = React.useState("Fire");
      return (
        <LightSettingsDialog
          open
          onClose={vi.fn()}
          ledPanel={{ ...BASE_PANEL, effect }}
          ledCmdStatus=""
          isDemoActive={false}
          rendererRef={rendererRef}
          onSendLedPatch={(patch, debounce) => {
            onSendLedPatch(patch, debounce);
            if (patch.effect) setEffect(patch.effect);
          }}
          onFetchLedCatalog={onFetchLedCatalog}
          onSaveLedEffectSource={onSaveLedEffectSource}
          onDeleteLedEffect={onDeleteLedEffect}
        />
      );
    }

    const container = mountDialog(<Wrapper />);
    await flushMicrotasks();

    // Open script tab and click "+ Новый эффект" when "custom" already exists
    const scriptTabBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Скрипт JS")
    );
    act(() => {
      scriptTabBtn!.click();
    });

    const newBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("+ Новый эффект")
    );
    expect(newBtn).toBeDefined();
    act(() => {
      newBtn!.click();
    });

    const idInput = container.querySelector('input[placeholder*="aurora_glow"]') as HTMLInputElement;
    expect(idInput).not.toBeNull();
    expect(idInput.value).toBe("custom_2");

    // Save custom_2 -> confirmation banner MUST survive post-save catalog reload & effect switch
    const saveBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "Сохранить"
    );
    act(() => {
      saveBtn!.click();
    });
    await flushMicrotasks();

    expect(onSaveLedEffectSource).toHaveBeenCalledWith("custom_2", expect.any(String));
    expect(onSendLedPatch).toHaveBeenCalledWith({ effect: "custom_2" }, false);
    expect(container.textContent).toContain("Эффект «custom_2» сохранён и проверен на Станции.");

    // Delete custom_2 -> deletion banner MUST survive post-delete catalog reload
    const deleteBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "Удалить"
    );
    expect(deleteBtn).toBeDefined();
    act(() => {
      deleteBtn!.click();
    });

    const confirmDeleteBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Подтвердить удаление")
    );
    expect(confirmDeleteBtn).toBeDefined();
    act(() => {
      confirmDeleteBtn!.click();
    });
    await flushMicrotasks();

    expect(onDeleteLedEffect).toHaveBeenCalledWith("custom_2");
    expect(container.textContent).toContain("Эффект «custom_2» удалён.");

    // Switching manually to another effect clears the notice
    const selectEl = container.querySelector("select") as HTMLSelectElement;
    expect(selectEl).not.toBeNull();
    act(() => {
      const setter = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, "value")?.set;
      setter?.call(selectEl, "Fire");
      selectEl.dispatchEvent(new Event("change", { bubbles: true }));
    });
    expect(container.textContent).not.toContain("Эффект «custom_2» удалён.");
  });
});
