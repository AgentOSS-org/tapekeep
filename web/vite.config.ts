import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

export default defineConfig({
  plugins: [react()],
  esbuild: { legalComments: "inline" },
  build: {
    outDir: resolve(import.meta.dirname, "../crates/tapekeep-server/dist"),
    emptyOutDir: true,
    minify: "esbuild",
    sourcemap: false,
    cssCodeSplit: false,
    rollupOptions: {
      input: resolve(import.meta.dirname, "index.html"),
      output: {
        banner: "/*! re2js\n" + readFileSync(resolve(import.meta.dirname, "node_modules/re2js/LICENSE"), "utf8") + "*/",
        entryFileNames: "assets/console.js",
        chunkFileNames: "assets/[name].js",
        assetFileNames: (info) =>
          info.names.some((n) => n.endsWith(".css")) ? "assets/console.css" : "assets/[name][extname]",
      },
    },
  },
});
