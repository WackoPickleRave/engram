import path from "path";
import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import tailwindcss from "@tailwindcss/vite";

export default defineConfig({
  plugins: [react(), tailwindcss()],
  resolve: {
    alias: {
      "@": path.resolve(__dirname, "./src"),
    },
  },
  build: {
    outDir: "dist",
    emptyOutDir: true,
    cssCodeSplit: false,
    rollupOptions: {
      output: {
        entryFileNames: "assets/app.js",
        chunkFileNames: "assets/[name].js",
        assetFileNames: (assetInfo) => {
          if (assetInfo.names?.some((n) => n.endsWith(".css"))) {
            return "assets/styles.css";
          }
          return "assets/[name][extname]";
        },
        manualChunks: undefined,
      },
    },
  },
  server: {
    port: 5173,
    fs: {
      allow: [
        __dirname,
        path.resolve(__dirname, "../docs"),
        path.resolve(__dirname, "../crates/room-calibrator/src/led_effects"),
      ],
    },
    proxy: {
      "/api": {
        target: "http://127.0.0.1:8099",
        changeOrigin: true,
        ws: true,
      },
      "/assets/novnc": {
        target: "http://127.0.0.1:8099",
        changeOrigin: true,
      },
      "/bark": {
        target: "http://127.0.0.1:8099",
        changeOrigin: true,
      },
      "/healthz": "http://127.0.0.1:8099",
      "/readyz": "http://127.0.0.1:8099",
    },
  },
});
