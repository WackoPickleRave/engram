// @vitest-environment jsdom
import React, { useState } from "react";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { describe, expect, it } from "vitest";
import { Input } from "@/andeus";
import "@/lib/memory-graph.js";

(globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;

describe("Andeus Input onChange contract", () => {
  it("passes string value (not event object) to onChange", () => {
    const received: string[] = [];

    function ControlledInput() {
      const [val, setVal] = useState("");
      return (
        <Input
          type="search"
          value={val}
          onChange={(next) => {
            received.push(next);
            setVal(next);
          }}
        />
      );
    }

    const container = document.createElement("div");
    document.body.appendChild(container);
    const root = createRoot(container);

    act(() => {
      root.render(<ControlledInput />);
    });

    const inputEl = container.querySelector("input") as HTMLInputElement;
    expect(inputEl).toBeTruthy();

    const valueSetter = Object.getOwnPropertyDescriptor(
      HTMLInputElement.prototype,
      "value"
    )?.set;

    act(() => {
      valueSetter?.call(inputEl, "музыка");
      inputEl.dispatchEvent(new Event("input", { bubbles: true }));
    });

    expect(received).toEqual(["музыка"]);
    expect(inputEl.value).toBe("музыка");

    act(() => {
      root.unmount();
    });
    container.remove();
  });
});

describe("EngramMemoryGraph search matching", () => {
  it("matches title, label, summary, path, and tags with or without #", () => {
    const canvas = document.createElement("canvas");
    Object.defineProperty(canvas, "getContext", {
      value: () => ({
        save() {},
        restore() {},
        scale() {},
        clearRect() {},
        createRadialGradient: () => ({ addColorStop() {} }),
        fillRect() {},
        fillText() {},
      }),
    });

    const GraphCtor = (window as unknown as {
      EngramMemoryGraph: new (canvas: HTMLCanvasElement) => {
        setSearchQuery: (q: unknown) => void;
        _matchesSearch: (node: Record<string, unknown>) => boolean;
      };
    }).EngramMemoryGraph;

    const graph = new GraphCtor(canvas);
    const node = {
      id: "topic:music",
      title: "Любимая музыка",
      summary: "Джаз и эмбиент вечером",
      path: "topics/music.md",
      tags: ["музыка", "#джаз"],
    };

    graph.setSearchQuery("  МУЗЫКА ");
    expect(graph._matchesSearch(node)).toBe(true);

    graph.setSearchQuery("#музыка");
    expect(graph._matchesSearch(node)).toBe(true);

    graph.setSearchQuery("джаз");
    expect(graph._matchesSearch(node)).toBe(true);

    graph.setSearchQuery("эмбиент");
    expect(graph._matchesSearch(node)).toBe(true);

    graph.setSearchQuery("несуществующее");
    expect(graph._matchesSearch(node)).toBe(false);

    graph.setSearchQuery("");
    expect(graph._matchesSearch(node)).toBe(true);
  });
});
