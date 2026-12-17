import React, { useEffect, useRef } from "react";
import "@/lib/led-renderer.js";
import type { EngramLedRendererInstance } from "@/hooks/useEngramCore";
import { cn } from "@/lib/utils";

export function LedBackground({
  onRendererReady,
  onVisibilityResume,
}: {
  onRendererReady: (renderer: EngramLedRendererInstance | null) => void;
  onVisibilityResume?: () => void;
}) {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const resumeRef = useRef(onVisibilityResume);
  resumeRef.current = onVisibilityResume;

  useEffect(() => {
    const canvas = canvasRef.current;
    const api = window.EngramLedRenderer;
    if (!canvas || !api) return;

    const renderer = new api.FrostedLedRenderer(canvas, {
      onVisibilityResume: () => resumeRef.current?.(),
    });
    renderer.start();
    onRendererReady(renderer);

    return () => {
      renderer.stop?.();
      onRendererReady(null);
    };
  }, [onRendererReady]);

  return <canvas ref={canvasRef} className="led-bg-canvas" aria-hidden="true" />;
}

export function LedPreviewCanvas({
  rendererRef,
  width = 280,
  height = 168,
  className,
  ariaLabel = "Превью 88-LED панели",
}: {
  rendererRef: React.MutableRefObject<EngramLedRendererInstance | null>;
  width?: number;
  height?: number;
  className?: string;
  ariaLabel?: string;
}) {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);

  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    let attached = false;

    const tryAttach = () => {
      const r = rendererRef.current;
      if (r && !attached) {
        r.attachPreview(canvas);
        attached = true;
      }
    };

    tryAttach();
    const timer = window.setInterval(() => {
      if (!attached) tryAttach();
      else window.clearInterval(timer);
    }, 150);

    return () => {
      window.clearInterval(timer);
      const r = rendererRef.current;
      if (r && attached) {
        if (typeof r.detachPreview === "function") {
          r.detachPreview(canvas);
        } else if (Array.isArray(r.previewCanvases)) {
          const idx = r.previewCanvases.indexOf(canvas);
          if (idx >= 0) r.previewCanvases.splice(idx, 1);
        } else if (r.previewCanvases instanceof Set) {
          r.previewCanvases.delete(canvas);
        }
      }
    };
  }, [rendererRef]);

  return (
    <canvas
      ref={canvasRef}
      width={width}
      height={height}
      aria-label={ariaLabel}
      className={cn(
        "block rounded-2xl border border-black/25 bg-[#0B1018] shadow-[inset_0_2px_10px_rgba(0,0,0,0.85),0_1px_0_rgba(255,255,255,0.08)]",
        className
      )}
    />
  );
}
