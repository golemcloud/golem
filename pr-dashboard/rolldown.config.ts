import { defineConfig } from "rolldown"

export default defineConfig([
  {
    input: "src/server.ts",
    platform: "node",
    resolve: { conditionNames: ["production", "node", "import", "default"] },
    output: {
      dir: "dist",
      format: "esm",
      entryFileNames: "server.mjs",
      codeSplitting: false,
      sourcemap: true
    }
  },
  {
    input: "src/client.ts",
    platform: "browser",
    resolve: { conditionNames: ["production", "browser", "import", "default"] },
    output: {
      dir: "dist/public",
      format: "esm",
      entryFileNames: "client.js",
      codeSplitting: false,
      minify: true,
      sourcemap: true
    }
  }
])
