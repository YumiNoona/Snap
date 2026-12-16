/** Product text must never interpolate backend diagnostics or local paths. */
export function userError(error: unknown): string {
  const text = (error instanceof Error ? error.message : String(error)).toLowerCase();
  if (text.includes("[media-import-busy]")) return "Finish or cancel the media import in the editor before recording.";
  if (text.includes("[cursor-name]")) return "Enter a cursor name between 1 and 48 characters.";
  if (text.includes("[cursor-exists]")) return "A custom cursor already uses this name. Choose another name.";
  if (text.includes("[cursor-size]")) return "Use a static PNG up to 512 × 512 pixels and smaller than 2 MB.";
  if (text.includes("[cursor-format]")) return "Choose a valid, undamaged PNG cursor image.";
  if (text.includes("[capture-protected]")) return "Windows excludes this window from recording. Capture protection must be turned off in the app or utility applying it before Snap can record this window.";
  if (text.includes("[capture-engine]")) return "The video engine needs the Windows capture fix. Update the video engine in Settings, then try again.";
  if (text.includes("[capture-empty]") || text.includes("no usable video")) return "The capture engine stopped delivering video. Update the video engine in Settings and try a short recording again. Recovery files are kept in the output folder.";
  if (text.includes("[capture-save]")) return "The video could not be finalized. Open the output folder to preserve its recovery files, check free space, then try again.";
  if (text.includes("[gpu-scaling]")) return "GPU resizing could not start. Choose Manual → Native resolution in recording settings and try again.";
  if (text.includes("[capture-start]")) return "The selected screen or window could not start capture. Restore the window, reselect the target, and try again. For full-screen games, use Full Screen capture.";
  if (text.includes("[capture-process]")) return "The recording engine could not launch. Update the video engine in Settings and check your recording folder.";
  if (text.includes("save as") || text.includes("recovery failed")) return "Use Save As to preserve your project, then try again.";
  if (text.includes("active export") || text.includes("finish or cancel")) return "Finish or cancel the current export, then try again.";
  if (text.includes("finish the current recording")) return "Stop the current recording before opening the editor.";
  if (text.includes("disk space") || text.includes("no space")) return "Free some disk space or choose another drive, then try again.";
  if (text.includes("access denied") || text.includes("permission") || text.includes("scoped")) return "Select the file again using Open or Save As to grant access.";
  if (text.includes("hardware") || text.includes("gpu-resident") || text.includes("nvenc")) return "No hardware encoder could start. Update your graphics driver and video engine, or enable Compatibility encoder fallback in Settings to allow CPU recording.";
  if (text.includes("ffmpeg") && (text.includes("missing") || text.includes("unavailable") || text.includes("cannot provide"))) return "Update the video engine in Settings, then try again.";
  if (text.includes("already") || text.includes("stale session") || text.includes("still finishing")) return "Wait for the current operation to finish, then try again.";
  if (text.includes("microphone") || text.includes("audio devices") || text.includes("camera")) return "Check the selected devices and Windows permissions, then try again.";
  if (text.includes("missing") || text.includes("no longer exists") || text.includes("does not exist")) return "The source file is unavailable. Select its current location using Open.";
  if (text.includes("timed out") || text.includes("stopped responding") || text.includes("stalled")) return "The operation stopped responding. Try again with a local drive and a lower resolution.";
  if (text.includes("different filename") || text.includes("overwrite")) return "Choose a different filename to preserve your source recording.";
  if (text.includes("unsupported snap project version")) return "This project needs a newer version of Snap. Update Snap before opening it.";
  return "The operation could not finish. Check your settings and try again.";
}
