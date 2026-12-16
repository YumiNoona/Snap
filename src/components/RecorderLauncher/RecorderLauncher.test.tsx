import { createElement } from "react";
import { act, create } from "react-test-renderer";
import { afterEach, expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import RecorderLauncher from "./RecorderLauncher";
import { AUTOMATIC_PROFILE_VERSION, DEFAULT_SETTINGS } from "../../lib/appSettings";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock("@tauri-apps/api/window", () => ({ getCurrentWindow: () => ({ minimize: vi.fn(async () => {}) }) }));
vi.mock("./MicrophoneFluid", () => ({ default: () => null }));
vi.mock("../shared/DonateButton", () => ({ default: () => null }));
vi.mock("../shared/Dropdown", () => ({ default: () => null }));
vi.mock("morphicons/react", () => ({ MorphIcon: () => null }));

afterEach(() => { vi.unstubAllGlobals(); vi.restoreAllMocks(); });

it("lets Full Screen start while camera/audio discovery is pending, shows preparation, and sends only one recording intent", async () => {
  const storage = new Map<string, string>();
  storage.set("snap.settings", JSON.stringify({ ...DEFAULT_SETTINGS, autoCheckUpdates: false, allowSoftwareEncoder: true,
    automaticRecordingProfile: { version: AUTOMATIC_PROFILE_VERSION, targetId: "monitor:1", sourceWidth: 1920, sourceHeight: 1080,
      summary: "Low-load profile", options: { fps: 30, bitrateMbps: 10, maxWidth: 1920, maxHeight: 1080, allowSoftwareEncoder: false } } }));
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("document", { body: { classList: { toggle: vi.fn(), remove: vi.fn() } } });
  vi.stubGlobal("localStorage", { getItem: (key: string) => storage.get(key) ?? null, setItem: (key: string, value: string) => storage.set(key, value) });
  let finishStart!: (value: unknown) => void;
  const starting = new Promise(resolve => { finishStart = resolve; });
  vi.mocked(invoke).mockImplementation(async (command) => {
    if (command === "enumerate_targets") return [{ id: "monitor:1", name: "Display 1", target_type: "monitor" }];
    if (command === "enumerate_video_devices" || command === "enumerate_audio_devices") return new Promise(() => {});
    if (command === "recover_recording_sessions") return [];
    if (command === "get_videos_dir") return "C:\\Videos\\Snap";
    if (command === "get_target_bounds") return { x: 0, y: 0, w: 1920, h: 1080 };
    if (command === "prepare_recording_data") return { dataDir: "C:\\Videos\\Snap\\test", logPath: "C:\\Videos\\Snap\\test\\events.json" };
    if (command === "start_recording_session") return starting;
    return null;
  });
  vi.spyOn(console, "error").mockImplementation(() => {});
  let renderer!: ReturnType<typeof create>;
  try {
    await act(async () => { renderer = create(createElement(RecorderLauncher, { onOpenEditor: vi.fn(), onOpenSettings: vi.fn(), onOpenTeleprompter: vi.fn() })); });
    await act(async () => { renderer.root.findAllByProps({ className: "focusee-card" })[0].props.onClick(); });
    expect(renderer.root.findByProps({ role: "status" }).findByType("span").children.join("")).toContain("Preparing recording");
    await act(async () => {
      for (const card of renderer.root.findAllByProps({ className: "focusee-card" }).slice(0, 3)) card.props.onClick();
    });
    const calls = vi.mocked(invoke).mock.calls;
    expect(calls.filter(([command]) => command === "start_recording_session")).toHaveLength(1);
    expect(calls.some(([command]) => command === "begin_region_selection" || command === "open_window_picker_window")).toBe(false);
    const request = calls.find(([command]) => command === "start_recording_session")![1] as { request: { recordingOptions: { allowSoftwareEncoder: boolean } } };
    expect(request.request.recordingOptions.allowSoftwareEncoder).toBe(true);
    await act(async () => { finishStart({ phase: "recording", error: "Audio could not start; screen recording continues" }); });
    expect(renderer.root.findByProps({ role: "status" }).findByType("span").children.join("")).toContain("Recording with a device warning");
  } finally {
    if (renderer) await act(async () => renderer.unmount());
  }
});
