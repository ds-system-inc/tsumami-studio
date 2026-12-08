import { defineConfig } from "vite";
import scalaJSPlugin from "@scala-js/vite-plugin-scalajs";

export default defineConfig({
  // Tauri から相対パスで読み込む
  base: "./",
  plugins: [scalaJSPlugin({ cwd: ".", projectID: "frontend" })],
  server: { port: 5173, strictPort: true },
  // Scala.js の出力は 1 つのモジュール(約 850 kB)で、分けられない
  // sbt でのコンパイルに時間がかかるのは当然なので、プラグインの時間の警告は出さない
  build: { chunkSizeWarningLimit: 1500, rolldownOptions: { checks: { pluginTimings: false } } },
  clearScreen: false,
});
