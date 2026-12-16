// Stage the same checksum-pinned engine used by portable Snap. The installer
// includes it, so first recording does not require WinGet or a network call.
import { createHash } from "node:crypto";
import { createReadStream, createWriteStream, existsSync } from "node:fs";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { Readable } from "node:stream";
import { pipeline } from "node:stream/promises";
import { spawnSync } from "node:child_process";
import path from "node:path";

const root = path.resolve(import.meta.dirname, "..");
const manifest = JSON.parse(await readFile(path.join(root, "src-tauri/resources/media-engine.json"), "utf8"));
const destination = path.join(root, "src-tauri/resources/media-tools");
const marker = path.join(destination, "ready");
if (existsSync(marker) && (await readFile(marker, "utf8")) === manifest.version && ["ffmpeg.exe", "ffprobe.exe", "LICENSE"].every(name => existsSync(path.join(destination, name)))) process.exit(0);
const cache = path.join(root, ".cache/media-engine");
await mkdir(cache, { recursive: true });
const archive = path.join(cache, `${manifest.version}.zip`);
async function digest(file) {
  const hash = createHash("sha256");
  for await (const bytes of createReadStream(file)) hash.update(bytes);
  return hash.digest("hex");
}
if (!existsSync(archive) || await digest(archive) !== manifest.sha256) {
  console.log(`Downloading verified recording engine ${manifest.version}…`);
  const response = await fetch(manifest.url, { signal: AbortSignal.timeout(900_000) });
  if (!response.ok || !response.body) throw new Error(`Recording engine download failed: ${response.status}`);
  await pipeline(Readable.fromWeb(response.body), createWriteStream(archive));
}
if (await digest(archive) !== manifest.sha256) throw new Error("Recording engine checksum mismatch");
await mkdir(destination, { recursive: true });
// Paths travel through environment variables, never executable shell text.
const result = spawnSync("powershell.exe", ["-NoProfile", "-NonInteractive", "-File", path.join(root, "scripts/Extract-Snap-MediaEngine.ps1")], {
  env: { ...process.env, SNAP_ENGINE_ARCHIVE: archive, SNAP_ENGINE_DESTINATION: destination }, stdio: "inherit",
});
if (result.status !== 0) throw new Error(`Recording engine extraction failed: ${result.error ?? result.status}`);
await writeFile(path.join(destination, "engine.json"), `${JSON.stringify(manifest, null, 2)}\n`);
await writeFile(marker, manifest.version);
console.log("Verified recording engine staged for the Windows installer.");
