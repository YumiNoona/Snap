import { spawnSync } from "node:child_process";
import path from "node:path";
const root = path.resolve(import.meta.dirname, "..");
const args = process.argv.slice(2);
if (args[0] === "build") {
  const staged = spawnSync(process.execPath, [path.join(root, "scripts/prepare-media-engine.mjs")], { stdio: "inherit" });
  if (staged.status !== 0) process.exit(staged.status ?? 1);
}
const result = spawnSync(process.execPath, [path.join(root, "node_modules/@tauri-apps/cli/tauri.js"), ...args], { stdio: "inherit" });
process.exit(result.status ?? 1);
