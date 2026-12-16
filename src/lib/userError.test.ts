import { expect, it } from "vitest";
import { userError } from "./userError";

it("reports actionable custom cursor validation errors without file paths", () => {
  expect(userError("[cursor-exists] C:\\Private\\image.png")).toContain("Choose another name");
  expect(userError("[cursor-name]")).toContain("48 characters");
  expect(userError("[cursor-size]")).toContain("512");
  expect(userError("[cursor-format]")).toContain("valid, undamaged PNG");
});

it("never shows diagnostic paths or arbitrary backend text in product errors", () => {
  const error = new Error("Access denied: C:\\Users\\private\\video.mp4; secret backend details");
  expect(userError(error)).toMatch(/Select the file again/);
  expect(userError(error)).not.toMatch(/private|secret|\.mp4/);
  expect(userError("Unexpected opaque IPC failure")).not.toContain("IPC");
  expect(userError("Use Save As to preserve the original project")).toMatch(/Save As/);
});

it("distinguishes capture and resizing failures from unavailable hardware", () => {
  expect(userError("[capture-protected] NVENC: private diagnostics")).toContain("Windows excludes this window");
  expect(userError("[capture-start] NVENC: no frames; C:\\private.mp4")).toContain("reselect the target");
  expect(userError("[gpu-scaling] NVENC: texture creation failed")).toContain("Native resolution");
  expect(userError("[capture-process] NVENC: access denied")).toContain("engine could not launch");
  expect(userError("No working hardware H.264 encoder was detected")).toContain("hardware encoder");
});

it("explains capture engine, empty recording and finalization failures without exposing diagnostics", () => {
  expect(userError("[capture-engine] old FFmpeg at C:\\private")).toContain("Windows capture fix");
  expect(userError("[capture-empty] header only at C:\\private")).toContain("stopped delivering video");
  expect(userError("[capture-save] C:\\private")).toContain("recovery files");
});
