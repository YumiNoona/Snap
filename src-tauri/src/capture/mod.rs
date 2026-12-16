use std::collections::HashSet;
use std::ffi::c_void;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::process::{background_command, recording_command, spawn_recording_child};

use serde::{Deserialize, Serialize};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::*;

macro_rules! eprintln {
    ($($arg:tt)*) => { crate::process::recording_diagnostic(format_args!($($arg)*)) };
}

// ── Target type ──────────────────────────────────────────────────────────────

#[derive(Clone, Serialize)]
pub struct DisplayTarget {
    pub id: String,
    pub name: String,
    pub target_type: String,
}

#[derive(Clone, Serialize)]
pub struct TargetBounds {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

#[derive(Clone, Copy, Deserialize)]
pub struct CaptureRegion {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordingOptions {
    pub fps: u32,
    pub bitrate_mbps: u32,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub allow_software_encoder: bool,
}

impl Default for RecordingOptions {
    fn default() -> Self {
        Self {
            fps: 30,
            bitrate_mbps: 10,
            max_width: None,
            max_height: None,
            allow_software_encoder: false,
        }
    }
}

impl RecordingOptions {
    fn sanitized(self) -> Self {
        Self {
            fps: if self.fps >= 50 {
                60
            } else if self.fps <= 26 {
                24
            } else {
                30
            },
            bitrate_mbps: self.bitrate_mbps.clamp(2, 50),
            max_width: self.max_width.map(|value| value.clamp(640, 7680)),
            max_height: self.max_height.map(|value| value.clamp(360, 4320)),
            allow_software_encoder: self.allow_software_encoder,
        }
    }
}

#[derive(Clone, Copy)]
struct CropRect {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GpuVendor {
    Nvidia,
    Amd,
    Intel,
    Other,
}

#[derive(Clone, Copy)]
struct GpuCapability {
    vendor: GpuVendor,
    dedicated_video_memory: u64,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordingRecommendation {
    pub options: RecordingOptions,
    pub encoder: String,
    pub hardware_encoding: bool,
    pub summary: String,
}

impl GpuVendor {
    fn encoder_rank(self, name: &str) -> u8 {
        // Prefer the encoder belonging to the capture adapter. Probing every
        // vendor first opens unnecessary devices on hybrid laptops. MF remains
        // a hardware fallback; the OS does not make it inherently cheaper.
        let preferred = match self {
            Self::Nvidia => "NVENC",
            Self::Amd => "AMD",
            Self::Intel => "Intel",
            Self::Other => "",
        };
        if !preferred.is_empty() && name.contains(preferred) {
            0
        } else if name.contains("Media Foundation") {
            1
        } else if name.contains("compatibility") {
            3
        } else {
            2
        }
    }
}

/// Physical-pixel bounds of a monitor or window target. The editor uses these to
/// map input-hook screen coordinates onto the recorded video frame.
#[tauri::command]
pub fn get_target_bounds(target_id: String) -> std::result::Result<TargetBounds, String> {
    unsafe {
        if let Some(hmon) = hmonitor_from_id(&target_id) {
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(hmon, &mut info).as_bool() {
                let r = info.rcMonitor;
                return Ok(TargetBounds {
                    x: r.left,
                    y: r.top,
                    w: r.right - r.left,
                    h: r.bottom - r.top,
                });
            }
        }
        if let Some(hwnd) = hwnd_from_id(&target_id) {
            let mut r = RECT::default();
            if GetWindowRect(hwnd, &mut r).is_ok() {
                return Ok(TargetBounds {
                    x: r.left,
                    y: r.top,
                    w: r.right - r.left,
                    h: r.bottom - r.top,
                });
            }
        }
    }
    Err(format!("Could not resolve bounds for target {target_id}"))
}

// ── Utility: get user's Videos directory path ────────────────────────────────

#[tauri::command]
pub fn get_videos_dir() -> std::result::Result<String, String> {
    let library = get_videos_root().join("Snap");
    std::fs::create_dir_all(&library)
        .map_err(|error| format!("Unable to create the Snap recording library: {error}"))?;
    Ok(library.to_string_lossy().to_string())
}

#[tauri::command]
pub fn get_exports_dir() -> std::result::Result<String, String> {
    let exports = std::path::PathBuf::from(get_videos_dir()?).join("Exports");
    std::fs::create_dir_all(&exports)
        .map_err(|error| format!("Unable to create the Snap export folder: {error}"))?;
    Ok(exports.to_string_lossy().to_string())
}

pub fn get_videos_root() -> std::path::PathBuf {
    use windows::Win32::UI::Shell::{FOLDERID_Videos, SHGetKnownFolderPath, KF_FLAG_DEFAULT};
    unsafe {
        if let Ok(path) = SHGetKnownFolderPath(&FOLDERID_Videos, KF_FLAG_DEFAULT, None) {
            let text = path.to_string().ok();
            windows::Win32::System::Com::CoTaskMemFree(Some(path.0 as *const c_void));
            if let Some(text) = text {
                return std::path::PathBuf::from(text);
            }
        }
    }
    let userprofile = std::env::var("USERPROFILE").unwrap_or_else(|_| ".".to_string());
    std::path::PathBuf::from(userprofile).join("Videos")
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordingPreflight {
    pub available_bytes: u64,
    pub required_bytes: u64,
    pub ffmpeg_available: bool,
    pub writable: bool,
}

/// Fast preflight performed before hooks, audio devices, or capture sessions
/// are opened. The estimate deliberately includes generous headroom for raw
/// audio, temporary files, and encoder bitrate spikes.
#[tauri::command]
pub async fn recording_preflight(
    output_path: String,
    expected_seconds: Option<u64>,
    bitrate_mbps: Option<u64>,
) -> std::result::Result<RecordingPreflight, String> {
    tauri::async_runtime::spawn_blocking(move || {
        recording_preflight_blocking(output_path, expected_seconds, bitrate_mbps)
    })
    .await
    .map_err(|error| format!("Recording preflight worker failed: {error}"))?
}

fn recording_preflight_blocking(
    output_path: String,
    expected_seconds: Option<u64>,
    bitrate_mbps: Option<u64>,
) -> std::result::Result<RecordingPreflight, String> {
    let output = std::path::PathBuf::from(&output_path);
    let parent = output.parent().unwrap_or_else(|| std::path::Path::new("."));
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("Cannot create recording folder: {error}"))?;
    let probe = parent.join(format!(
        ".snap-write-test-{}-{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let mut probe_file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .map_err(|error| format!("Recording folder is not writable: {error}"))?;
    let writable = probe_file
        .write_all(b"snap")
        .and_then(|_| probe_file.sync_all())
        .is_ok();
    drop(probe_file);
    let _ = std::fs::remove_file(&probe);
    if !writable {
        return Err(format!(
            "Recording folder is not writable: {}",
            parent.display()
        ));
    }
    let available_bytes = fs2::available_space(parent)
        .map_err(|error| format!("Cannot inspect free disk space: {error}"))?;
    let seconds = expected_seconds.unwrap_or(60).clamp(60, 86_400);
    let video_bytes_per_second = bitrate_mbps.unwrap_or(8).clamp(2, 50) * 125_000;
    let audio_bytes_per_second = 288_000u64;
    // Live fragments and the editor-ready file coexist during finalization.
    let required_bytes = (seconds
        .saturating_mul(video_bytes_per_second + audio_bytes_per_second)
        .saturating_mul(2))
    .saturating_add(536_870_912)
    .max(1_073_741_824);
    if available_bytes < required_bytes {
        return Err(format!("Not enough disk space. Snap needs at least {:.1} GB free for this recording estimate; {:.1} GB is available.", required_bytes as f64 / 1_073_741_824.0, available_bytes as f64 / 1_073_741_824.0));
    }
    require_capture_engine()?;
    Ok(RecordingPreflight {
        available_bytes,
        required_bytes,
        ffmpeg_available: true,
        writable,
    })
}

/// Choose a low-load starting profile without opening encoder sessions.
/// Only the real capture pipeline can verify that an encoder works.
#[tauri::command]
pub async fn recommend_recording_options(
    target_id: String,
) -> std::result::Result<RecordingRecommendation, String> {
    tauri::async_runtime::spawn_blocking(move || recommend_recording_options_blocking(&target_id))
        .await
        .map_err(|error| format!("Recording capability check failed: {error}"))?
}

fn recommend_recording_options_blocking(
    target_id: &str,
) -> std::result::Result<RecordingRecommendation, String> {
    let capability = target_gpu_capability(target_id);
    let bounds = get_target_bounds(target_id.to_string())?;
    let options = automatic_options(capability, bounds.w.max(2) as u32, bounds.h.max(2) as u32);
    let (width, height) = constrained_size(bounds.w.max(2) as u32, bounds.h.max(2) as u32, options);
    Ok(RecordingRecommendation {
        options,
        encoder: "Automatic hardware selection".into(),
        hardware_encoding: true,
        summary: format!("{width}×{height} at {} FPS, {} Mbps; hardware encoder selected at capture startup", options.fps, options.bitrate_mbps),
    })
}

fn automatic_options(capability: GpuCapability, width: u32, height: u32) -> RecordingOptions {
    // Reserve headroom for the application being recorded. Shared-memory and
    // small GPUs use 720p; larger discrete adapters use at most 1080p. 60 FPS
    // and native 4K remain available as deliberate manual choices.
    let shared = capability.dedicated_video_memory < 2 * 1024 * 1024 * 1024;
    let mut options = RecordingOptions {
        max_width: Some(if shared { 1280 } else { 1920 }),
        max_height: Some(if shared { 720 } else { 1080 }),
        ..RecordingOptions::default()
    };
    let (w, h) = constrained_size(width, height, options);
    options.bitrate_mbps = if u64::from(w) * u64::from(h) <= 1280 * 720 { 6 } else { 10 };
    options
}

#[tauri::command]
pub async fn install_ffmpeg() -> std::result::Result<String, String> {
    tauri::async_runtime::spawn_blocking(crate::media_engine::install)
    .await
    .map_err(|error| format!("FFmpeg installer failed: {error}"))?
}

// ── Capture handle (held by the Tauri command thread) ────────────────────────

struct CaptureHandle {
    is_recording: Arc<AtomicBool>,
    is_paused: Arc<AtomicBool>,
    resume_ready: Arc<AtomicBool>,
    done_rx: tokio::sync::oneshot::Receiver<std::result::Result<(), String>>,
}

#[derive(Clone)]
struct CaptureRuntime {
    is_recording: Arc<AtomicBool>,
    is_paused: Arc<AtomicBool>,
    resume_ready: Arc<AtomicBool>,
    startup_tx: std::sync::mpsc::Sender<std::result::Result<(), String>>,
}

static STATE: Mutex<Option<CaptureHandle>> = Mutex::new(None);
pub(crate) fn recording_is_active() -> bool {
    STATE.lock().map(|state| state.is_some()).unwrap_or(true)
}
const RESILIENT_MP4_MOVFLAGS: &str = "+frag_keyframe+empty_moov+default_base_moof";
const EDITOR_READY_MOVFLAGS: &str = "+faststart";

fn editor_ready_fps_filter(fps: u32) -> String {
    format!("fps=fps={}:round=near:start_time=0", fps.clamp(24, 60))
}

// ── Helpers ──────────────────────────────────────────────────────────────────

fn hmonitor_from_id(id: &str) -> Option<HMONITOR> {
    id.strip_prefix("monitor:")
        .and_then(|s| s.parse::<usize>().ok())
        .map(|v| HMONITOR(v as *mut c_void))
}

fn hwnd_from_id(id: &str) -> Option<HWND> {
    id.strip_prefix("window:")
        .and_then(|s| s.parse::<usize>().ok())
        .map(|v| HWND(v as *mut c_void))
}

/// Window capture needs the game presenting frames, not minimized behind Snap.
/// Do this only for an explicit recording start, never for picker previews.
fn prepare_window_capture(target_id: &str) -> std::result::Result<(), String> {
    let Some(window) = hwnd_from_id(target_id) else { return Ok(()) };
    unsafe {
        if !IsWindow(Some(window)).as_bool() {
            return Err("[capture-start] The selected window no longer exists".into());
        }
        if window_capture_protected(window) {
            return Err("[capture-protected] Windows excludes the selected window from capture (display affinity). Snap cannot record it while this protection is enabled.".into());
        }
        if IsIconic(window).as_bool() { let _ = ShowWindow(window, SW_RESTORE); }
        let _ = SetForegroundWindow(window);
    }
    Ok(())
}

fn capture_affinity_blocks_recording(affinity: u32) -> bool {
    affinity != WDA_NONE.0
}

fn window_capture_protected(window: HWND) -> bool {
    let mut affinity = 0u32;
    unsafe { GetWindowDisplayAffinity(window, &mut affinity) }.is_ok()
        && capture_affinity_blocks_recording(affinity)
}

/// A bounded one-shot preview. No live preview stream or background polling.
#[tauri::command]
pub async fn window_preview(target_id: String) -> std::result::Result<Option<Vec<u8>>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let Some(window) = hwnd_from_id(&target_id) else { return Ok(None) };
        if STATE.lock().map_err(|e| e.to_string())?.is_some()
            || unsafe { !IsWindow(Some(window)).as_bool() || IsIconic(window).as_bool() }
            || window_capture_protected(window) {
            return Ok(None);
        }
        // Static windows may emit only one WGC frame. Do not discard initial
        // frames waiting for a repaint; the picker validates image content.
        let preview_pacing = if capture_features().is_ok_and(|features| features.idle_frames) { ":dup_frames=0" } else { "" };
        let source = format!("gfxcapture=hwnd={}:capture_cursor=0:capture_border=0:display_border=0{preview_pacing}:max_framerate=10:width=384:height=216:resize_mode=scale_aspect:output_fmt=8bit,hwdownload,format=bgra", window.0 as usize);
        let mut command = background_command("ffmpeg");
        command.args(["-hide_banner", "-v", "error", "-filter_complex", &source, "-frames:v", "1", "-c:v", "mjpeg", "-q:v", "5", "-f", "image2pipe", "pipe:1"])
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = spawn_recording_child(&mut command).map_err(|error| format!("Window preview could not start: {error}"))?;
        let Some(stdout) = child.stdout.take() else { let _ = child.kill(); let _ = child.wait(); return Ok(None) };
        let reader = thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = stdout.take(256 * 1024).read_to_end(&mut bytes);
            bytes
        });
        let stderr = child.stderr.take();
        let error_reader = thread::spawn(move || stderr.map(read_diagnostics).unwrap_or_default());
        let started = Instant::now();
        let success = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.success(),
                Err(_) => break false,
                _ => {}
            }
            if started.elapsed() > Duration::from_secs(4)
                || STATE.lock().map(|state| state.is_some()).unwrap_or(true) { break false; }
            thread::sleep(Duration::from_millis(20));
        };
        if !success { let _ = child.kill(); }
        let _ = child.wait();
        let bytes = reader.join().unwrap_or_default();
        let diagnostic = error_reader.join().unwrap_or_default();
        if !success && !diagnostic.trim().is_empty() {
            return Err(format!("Window preview failed: {}", diagnostic.trim()));
        }
        Ok((success && bytes.starts_with(&[0xff, 0xd8]) && bytes.ends_with(&[0xff, 0xd9])).then_some(bytes))
    }).await.map_err(|e| e.to_string())?
}

/// Resolve the owning process for an exact window capture. Display and custom
/// region captures deliberately return `None` because their pixels may contain
/// audio from more than one application.
pub(crate) fn process_id_for_target(target_id: &str) -> Option<u32> {
    let hwnd = hwnd_from_id(target_id)?;
    let mut process_id = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut process_id));
    }
    (process_id != 0).then_some(process_id)
}

fn widestr_to_string(wide: &[u16]) -> String {
    let len = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
    String::from_utf16_lossy(&wide[..len])
}

#[derive(Clone, Copy)]
struct CaptureFeatures { idle_frames: bool, bounded_queue: bool }

fn capture_features() -> std::result::Result<CaptureFeatures, String> {
    // Cache by executable path, not for the lifetime of Snap: installation can
    // replace a PATH engine while the launcher remains open.
    static CACHE: OnceLock<Mutex<Option<(std::path::PathBuf, CaptureFeatures)>>> = OnceLock::new();
    let path = crate::process::media_tool_path("ffmpeg").ok_or("[capture-engine] FFmpeg is unavailable")?;
    let mut cache = CACHE.get_or_init(|| Mutex::new(None)).lock().map_err(|e| e.to_string())?;
    if let Some((cached_path, features)) = cache.as_ref() {
        if *cached_path == path { return Ok(*features); }
    }
    let mut help = background_command(&path);
    help.args(["-hide_banner", "-h", "filter=gfxcapture"]);
    let output = crate::process::probe_output(help).map_err(|e| format!("[capture-engine] Cannot inspect FFmpeg: {e}"))?;
    let text = format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    let mut help = background_command(&path);
    help.args(["-hide_banner", "-h", "full"]);
    let full = crate::process::probe_output(help).map_err(|e| format!("[capture-engine] Cannot inspect FFmpeg: {e}"))?;
    let bounded_queue = String::from_utf8_lossy(&full.stdout).contains("filter_buffered_frames") || String::from_utf8_lossy(&full.stderr).contains("filter_buffered_frames");
    let features = CaptureFeatures { idle_frames: output.status.success() && text.contains("dup_frames"), bounded_queue };
    *cache = Some((path, features));
    Ok(features)
}

fn require_capture_engine() -> std::result::Result<(), String> {
    if !capture_features()?.idle_frames {
        return Err("[capture-engine] FFmpeg needs the Windows idle-frame capture fix. Update the video engine before recording.".into());
    }
    let mut command = background_command("ffprobe");
    command.arg("-version");
    if !crate::process::probe_output(command).is_ok_and(|output| output.status.success()) {
        return Err("[capture-engine] FFmpeg's ffprobe companion is unavailable".into());
    }
    Ok(())
}

fn constrained_size(width: u32, height: u32, options: RecordingOptions) -> (u32, u32) {
    let Some(max_width) = options.max_width else {
        return (width & !1, height & !1);
    };
    let max_height = options.max_height.unwrap_or(u32::MAX);
    if width <= max_width && height <= max_height {
        return (width & !1, height & !1);
    }
    let scale =
        (max_width as f64 / width.max(1) as f64).min(max_height as f64 / height.max(1) as f64);
    (
        ((width as f64 * scale).round() as u32).max(2) & !1,
        ((height as f64 * scale).round() as u32).max(2) & !1,
    )
}

fn gfxcapture_common(width: u32, height: u32, options: RecordingOptions) -> String {
    let (output_width, output_height) = constrained_size(width, height, options);
    format!(
        "capture_cursor=0:capture_border=0:display_border=0:dup_frames=1:max_framerate={}:width={output_width}:height={output_height}:resize_mode=scale_aspect:output_fmt=8bit",
        options.fps
    )
}

fn gfxcapture_source(
    target_id: &str,
    crop: Option<CropRect>,
    options: RecordingOptions,
) -> Option<(String, String)> {
    if let Some(hwnd) = hwnd_from_id(target_id) {
        let bounds = get_target_bounds(target_id.to_string()).unwrap_or(TargetBounds {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        });
        let common = gfxcapture_common(bounds.w.max(2) as u32, bounds.h.max(2) as u32, options);
        let source = format!("gfxcapture=hwnd={}:{common}", hwnd.0 as usize);
        return Some((source, "window".to_string()));
    }
    let monitor = hmonitor_from_id(target_id)?;
    let Some(crop) = crop else {
        let bounds = get_target_bounds(target_id.to_string()).unwrap_or(TargetBounds {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        });
        let common = gfxcapture_common(bounds.w.max(2) as u32, bounds.h.max(2) as u32, options);
        return Some((
            format!("gfxcapture=hmonitor={}:{common}", monitor.0 as usize),
            "full display".to_string(),
        ));
    };
    let bounds = get_target_bounds(target_id.to_string()).ok()?;
    let source = gfxcapture_region_source(
        monitor.0 as usize,
        crop,
        bounds.w.max(0) as u32,
        bounds.h.max(0) as u32,
        options,
    );
    Some((source, "custom region".to_string()))
}

fn gfxcapture_region_source(
    monitor: usize,
    crop: CropRect,
    monitor_width: u32,
    monitor_height: u32,
    options: RecordingOptions,
) -> String {
    let right = monitor_width.saturating_sub(crop.x.saturating_add(crop.w));
    let bottom = monitor_height.saturating_sub(crop.y.saturating_add(crop.h));
    let common = gfxcapture_common(crop.w, crop.h, options);
    format!("gfxcapture=hmonitor={monitor}:crop_left={}:crop_top={}:crop_right={right}:crop_bottom={bottom}:{common}", crop.x, crop.y)
}

/// Resolve indices on the actual display adapter, never a global monitor index.
fn duplication_target(target_id: &str) -> std::result::Result<(u32, u32), String> {
    let monitor = hmonitor_from_id(target_id).ok_or("Select a display for full-screen recording")?;
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.map_err(|e| e.to_string())?;
    for adapter_index in 0u32.. {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(adapter_index) }) else { break };
        for output_index in 0u32.. {
            let Ok(output) = (unsafe { adapter.EnumOutputs(output_index) }) else { break };
            if unsafe { output.GetDesc() }.is_ok_and(|desc| desc.Monitor == monitor && desc.AttachedToDesktop.as_bool()) {
                return Ok((adapter_index, output_index));
            }
        }
    }
    Err("The selected display is disconnected. Select the game display again.".into())
}

fn duplication_source(output_index: u32, width: u32, height: u32, options: RecordingOptions) -> String {
    let (w, h) = constrained_size(width, height, options);
    let capture = format!("ddagrab=output_idx={output_index}:framerate={}:draw_mouse=0:output_fmt=bgra", options.fps);
    // Avoid allocating a scaler's video-encoder texture on drivers that cannot
    // support it, especially when no resizing is needed in the first place.
    if w == width && h == height { capture } else {
        format!("{capture},scale_d3d11=width={w}:height={h}:format=nv12")
    }
}

// ── Enumerate targets (runs fine on any thread) ──────────────────────────────

#[tauri::command]
pub async fn enumerate_targets() -> std::result::Result<Vec<DisplayTarget>, String> {
    tauri::async_runtime::spawn_blocking(|| {
        let mut targets = Vec::new();
        enumerate_monitors(&mut targets).map_err(|e| format!("{e}"))?;
        enumerate_windows(&mut targets);
        Ok(targets)
    }).await.map_err(|e| format!("Display discovery failed: {e}"))?
}

fn enumerate_monitors(targets: &mut Vec<DisplayTarget>) -> Result<()> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };

    for adapter_idx in 0u32.. {
        let adapter: IDXGIAdapter1 = match unsafe { factory.EnumAdapters1(adapter_idx) } {
            Ok(a) => a,
            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(_) => continue,
        };

        for output_idx in 0u32.. {
            let output: IDXGIOutput = match unsafe { adapter.EnumOutputs(output_idx) } {
                Ok(o) => o,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(_) => continue,
            };

            let desc = unsafe { output.GetDesc()? };
            if desc.Monitor.is_invalid() || !desc.AttachedToDesktop.as_bool() {
                continue;
            }

            targets.push(DisplayTarget {
                id: format!("monitor:{}", desc.Monitor.0 as usize),
                name: format!("{} · {}×{}", widestr_to_string(&desc.DeviceName).trim_start_matches("\\\\.\\"), desc.DesktopCoordinates.right-desc.DesktopCoordinates.left, desc.DesktopCoordinates.bottom-desc.DesktopCoordinates.top),
                target_type: "monitor".to_string(),
            });
        }
    }

    Ok(())
}

/// FFmpeg's `ddagrab=output_idx=` is relative to the adapter backing its D3D11
/// device. Without an explicit FFmpeg adapter selection that is adapter zero,
/// so never pass a global cross-adapter index here.
fn target_gpu_capability(target_id: &str) -> GpuCapability {
    let monitor = hmonitor_from_id(target_id).or_else(|| {
        hwnd_from_id(target_id)
            .map(|window| unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) })
    });
    let Some(monitor) = monitor else {
        return GpuCapability {
            vendor: GpuVendor::Other,
            dedicated_video_memory: 0,
        };
    };
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return GpuCapability {
            vendor: GpuVendor::Other,
            dedicated_video_memory: 0,
        };
    };
    for adapter_index in 0u32.. {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(adapter_index) }) else {
            break;
        };
        for output_index in 0u32.. {
            let Ok(output) = (unsafe { adapter.EnumOutputs(output_index) }) else {
                break;
            };
            if unsafe { output.GetDesc() }.is_ok_and(|description| description.Monitor == monitor) {
                let description = unsafe { adapter.GetDesc1() }.unwrap_or_default();
                let vendor = match description.VendorId {
                    0x10de => GpuVendor::Nvidia,
                    0x1002 | 0x1022 => GpuVendor::Amd,
                    0x8086 => GpuVendor::Intel,
                    _ => GpuVendor::Other,
                };
                return GpuCapability {
                    vendor,
                    dedicated_video_memory: description.DedicatedVideoMemory as u64,
                };
            }
        }
    }
    GpuCapability {
        vendor: GpuVendor::Other,
        dedicated_video_memory: 0,
    }
}

fn target_gpu_vendor(target_id: &str) -> GpuVendor {
    target_gpu_capability(target_id).vendor
}

fn enumerate_windows(targets: &mut Vec<DisplayTarget>) {
    struct Ctx<'a> {
        targets: &'a mut Vec<DisplayTarget>,
    }

    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut Ctx);

        let mut process_id = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut process_id));
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&raw mut cloaked).cast(), std::mem::size_of_val(&cloaked) as u32);
        if process_id == std::process::id() || cloaked != 0 || !IsWindowVisible(hwnd).as_bool() {
            return BOOL::from(true);
        }

        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if (style & WS_EX_TOOLWINDOW.0) != 0
            || ((style & WS_EX_APPWINDOW.0) == 0 && GetWindow(hwnd, GW_OWNER).is_ok_and(|owner| !owner.is_invalid())) {
            return BOOL::from(true);
        }

        let mut text = [0u16; 256];
        let len = GetWindowTextW(hwnd, &mut text);
        if len == 0 {
            return BOOL::from(true);
        }

        ctx.targets.push(DisplayTarget {
            id: format!("window:{}", hwnd.0 as usize),
            name: widestr_to_string(&text),
            target_type: "window".to_string(),
        });

        BOOL::from(true)
    }

    let mut ctx = Ctx { targets };
    unsafe {
        let _ = EnumWindows(Some(callback), LPARAM((&raw mut ctx) as isize));
    }
}

// ── Start recording (async — never blocks the UI thread) ─────────────────────

#[tauri::command]
pub async fn start_recording(
    target_id: String,
    output_path: String,
    region: Option<CaptureRegion>,
    options: Option<RecordingOptions>,
) -> std::result::Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        start_recording_blocking(target_id, output_path, region, options)
    })
    .await
    .map_err(|error| format!("Capture startup worker failed: {error}"))?
}

fn start_recording_blocking(
    target_id: String,
    output_path: String,
    region: Option<CaptureRegion>,
    options: Option<RecordingOptions>,
) -> std::result::Result<(), String> {
    let _analysis_guard = crate::auto_clips::before_capture()?;
    require_capture_engine()?;
    if !Path::new(&output_path).is_absolute() || Path::new(&output_path).exists() {
        return Err("Recording requires a new absolute output path; existing recordings will not be overwritten".into());
    }
    let gpu_vendor = target_gpu_vendor(&target_id);
    let options = options.unwrap_or_default().sanitized();
    prepare_window_capture(&target_id)?;
    if let Some(selected) = region {
        if selected.w < 256 || selected.h < 144 {
            return Err("Recording region must be at least 256x144 pixels".to_string());
        }
    }
    let mut guard = STATE.lock().map_err(|e| e.to_string())?;
    if guard.is_some() {
        return Err("Recording already in progress".to_string());
    }

    let is_recording = Arc::new(AtomicBool::new(true));
    let is_paused = Arc::new(AtomicBool::new(false));
    let resume_ready = Arc::new(AtomicBool::new(true));
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let (startup_tx, startup_rx) = std::sync::mpsc::channel::<std::result::Result<(), String>>();
    let runtime = CaptureRuntime {
        is_recording: is_recording.clone(),
        is_paused: is_paused.clone(),
        resume_ready: resume_ready.clone(),
        startup_tx: startup_tx.clone(),
    };
    let target_bounds = get_target_bounds(target_id.clone()).ok();
    let crop = region.and_then(|selected| {
        target_bounds.map(|bounds| {
            let left = (selected.x - bounds.x).clamp(0, bounds.w.saturating_sub(2));
            let top = (selected.y - bounds.y).clamp(0, bounds.h.saturating_sub(2));
            let max_w = bounds.w - left;
            let max_h = bounds.h - top;
            let mut w = selected.w.clamp(2, max_w) as u32;
            let mut h = selected.h.clamp(2, max_h) as u32;
            w -= w % 2;
            h -= h % 2;
            CropRect {
                x: left as u32,
                y: top as u32,
                w: w.max(2),
                h: h.max(2),
            }
        })
    });

    // Use std::thread::spawn instead of tokio::task::spawn_blocking to guarantee
    // a fresh thread with no prior COM initialization (avoids RPC_E_CHANGED_MODE).
    thread::spawn(move || {
        let result =
            run_capture_thread(&target_id, &output_path, crop, options, gpu_vendor, runtime);
        if let Err(error) = &result {
            let _ = startup_tx.send(Err(error.clone()));
        }
        let _ = done_tx.send(result);
    });

    *guard = Some(CaptureHandle {
        is_recording: is_recording.clone(),
        is_paused,
        resume_ready,
        done_rx,
    });
    // Keep the handle registered on startup failure so coordinated cleanup
    // can await the worker before permitting another recording.
    match startup_rx.recv_timeout(Duration::from_secs(30)) {
        Ok(Ok(())) => {}
        Ok(Err(error)) => return Err(error),
        Err(_) => {
            is_recording.store(false, Ordering::SeqCst);
            return Err("Recorder failed to initialize within 30 seconds".to_string());
        }
    }

    Ok(())
}

/// Pause (true) or resume (false) the current recording. While paused, no
/// video frames are written to FFmpeg — the paused segment is omitted from
/// the output file entirely.
#[tauri::command]
pub fn set_paused(paused: bool) -> std::result::Result<(), String> {
    let resume_ready = {
        let guard = STATE.lock().map_err(|e| e.to_string())?;
        let handle = guard
            .as_ref()
            .ok_or_else(|| "No recording is active".to_string())?;
        if paused {
            handle.resume_ready.store(false, Ordering::Release);
        }
        handle.is_paused.store(paused, Ordering::SeqCst);
        handle.resume_ready.clone()
    };
    if !paused {
        let deadline = Instant::now() + Duration::from_secs(6);
        while !resume_ready.load(Ordering::Acquire) {
            if Instant::now() >= deadline {
                return Err("Video capture did not resume within 6 seconds".to_string());
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
    eprintln!("[Snap] Recording {}paused", if paused { "" } else { "un" });
    Ok(())
}

// ── Stop recording (async — never blocks the UI thread) ──────────────────────

#[tauri::command]
pub async fn stop_recording() -> std::result::Result<(), String> {
    let handle = {
        let mut guard = STATE.lock().map_err(|e| e.to_string())?;
        guard
            .take()
            .ok_or_else(|| "No recording in progress".to_string())?
    };

    eprintln!("[Snap] Signaling capture thread to stop...");
    handle.is_recording.store(false, Ordering::SeqCst);

    match handle.done_rx.await {
        Ok(result) => result,
        Err(_) => Err("Capture thread failed (no result)".to_string()),
    }
}

// ── Capture thread (runs on a dedicated OS thread via thread::spawn) ─────────

fn run_capture_thread(
    target_id: &str,
    output_path: &str,
    crop: Option<CropRect>,
    options: RecordingOptions,
    gpu_vendor: GpuVendor,
    runtime: CaptureRuntime,
) -> std::result::Result<(), String> {
    // Resolve the absolute output path now, before we hand it to FFmpeg
    let abs_path = match std::path::absolute(output_path) {
        Ok(p) => p,
        Err(_) => std::path::PathBuf::from(output_path),
    };
    eprintln!(
        "[Snap] Step 4/7: FFmpeg output path resolved to: {}",
        abs_path.display()
    );

    // Ensure the parent directory exists
    if let Some(parent) = abs_path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            eprintln!("[Snap] WARNING: could not create output directory: {e}");
        }
    }

    // Full-screen games can bypass the compositor's desktop image. Capture
    // the selected output via Desktop Duplication, on its owning adapter.
    // Keep the selected duplication target even if resizing needs compatible
    // frame transfer on a driver that rejects GPU scaling textures.
    if hmonitor_from_id(target_id).is_some() && crop.is_none() {
        let (adapter, output) = duplication_target(target_id)?;
        let bounds = get_target_bounds(target_id.to_string())?;
        let source = duplication_source(output, bounds.w.max(2) as u32, bounds.h.max(2) as u32, options);
        return run_segmented_gpu_capture(&source, "full display (game-compatible DXGI)", Some(adapter), &abs_path, options, gpu_vendor, runtime);
    }
    // Prefer Windows.Graphics.Capture for windows and regions.
    // Its compositor-friendly monitor path does not hold Desktop Duplication's
    // output surface continuously, which can starve Chromium video overlays on
    // some hybrid/NVIDIA laptops even when Task Manager reports modest load.
    if capture_features()?.idle_frames {
        if let Some((source, label)) = gfxcapture_source(target_id, crop, options) {
            return run_segmented_gpu_capture(
                &source, &label, None, &abs_path, options, gpu_vendor, runtime,
            );
        }
    }
    Err("[capture-start] The selected screen or window is no longer available. Select the target again.".to_string())
}

fn run_segmented_gpu_capture(
    source: &str,
    source_label: &str,
    adapter: Option<u32>,
    output_path: &Path,
    options: RecordingOptions,
    gpu_vendor: GpuVendor,
    runtime: CaptureRuntime,
) -> std::result::Result<(), String> {
    let CaptureRuntime {
        is_recording,
        is_paused,
        resume_ready,
        startup_tx,
    } = runtime;
    let stem = output_path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy();
    let parent = output_path.parent().unwrap_or_else(|| Path::new("."));
    let mut parts = Vec::new();
    let mut part_index = 0usize;
    let mut recovery_attempts = 0usize;
    let mut consecutive_failures = 0usize;
    let mut started = false;
    let mut last_diagnostics = String::new();
    let mut excluded_encoders = HashSet::new();
    let mut terminal_failure = None;
    let mut total_frames = 0u64;
    let mut summary = crate::recording_health::RecordingHealth::default();
    let display_capture = source.starts_with("ddagrab=");

    while is_recording.load(Ordering::Relaxed) {
        let part = parent.join(format!("{stem}.capture-part-{part_index}.mp4"));
        let _ = std::fs::remove_file(&part);
        let SpawnedCapture {
            mut child,
            mut control,
            encoder,
            encoded_timeline,
            progress,
            progress_reader,
            stderr_reader,
        } = match spawn_gpu_capture(source, adapter, &part, options, gpu_vendor, &excluded_encoders) {
            Ok(value) => value,
            Err(error) if started => {
                // Exclusive full-screen transitions can temporarily make duplication
                // unavailable. Keep the selected GPU encoder eligible while the
                // display settles instead of abandoning a recoverable recording.
                recovery_attempts += 1;
                consecutive_failures += 1;
                if consecutive_failures <= 5 {
                    last_diagnostics = error;
                    thread::sleep(Duration::from_millis(350));
                    continue;
                }
                terminal_failure = Some(format!("Capture could not restart after display reset: {error}"));
                break;
            }
            Err(error) => return Err(error),
        };

        if !started {
            // FFmpeg normalizes the first encoded frame to media time zero.
            // Anchor the shared audio/input epoch to that frame, not process
            // launch: GPU/filter initialization can take more than a second
            // on some laptops, which otherwise becomes leading WAV time and
            // makes speech visibly trail the picture.
            crate::input_hook::mark_capture_start_with_lead(encoded_timeline);
            let _ = startup_tx.send(Ok(()));
            started = true;
        } else {
            // The encoder is alive again after a coordinated pause. Audio and
            // input remain paused until set_paused(false) observes this flag.
            crate::input_hook::mark_capture_resume_with_lead(encoded_timeline);
            resume_ready.store(true, Ordering::Release);
        }
        if !summary.encoders.iter().any(|item| item == encoder) { summary.encoders.push(encoder.to_string()); }
        eprintln!("[Snap] GPU {source_label} segment {part_index} started ({encoder})");
        let mut exited = false;
        let mut paused_segment = false;
        let mut segment_exit_ok = true;
        let mut segment_exit_status = String::new();
        let mut health_check = Instant::now();
        let segment_started = Instant::now();
        let mut last_progress_frame = progress.frame.load(Ordering::Relaxed);
        let mut stalled_checks = 0u32;
        while is_recording.load(Ordering::Relaxed) {
            if let Ok(Some(status)) = child.try_wait() {
                eprintln!("[Snap] GPU capture segment ended ({status}); attempting recovery");
                segment_exit_ok = status.success();
                segment_exit_status = status.to_string();
                exited = true;
                break;
            }
            if is_paused.load(Ordering::Acquire) {
                paused_segment = true;
                break;
            }
            if health_check.elapsed() >= Duration::from_secs(5) {
                health_check = Instant::now();
                if let Ok(free) = fs2::available_space(parent) {
                    if free < 536_870_912 {
                        terminal_failure = Some(format!("Recording stopped safely because disk space fell below 512 MB ({} MB remaining)", free / 1_048_576));
                        break;
                    }
                }
                let frame = progress.frame.load(Ordering::Relaxed);
                let media_us = progress.out_time_us.load(Ordering::Relaxed);
                let size = std::fs::metadata(&part)
                    .map(|value| value.len())
                    .unwrap_or(0);
                eprintln!(
                    "[Snap] Capture health: frame={frame}, media={:.1}s, segment={:.1} MB",
                    media_us as f64 / 1_000_000.0,
                    size as f64 / 1_048_576.0
                );
                if frame == last_progress_frame {
                    summary.quiet_intervals += 1;
                    eprintln!("[Snap] No new encoded frame in 5 seconds; the target may be static or temporarily unavailable");
                }
                stalled_checks = if frame == last_progress_frame { stalled_checks + 1 } else { 0 };
                last_progress_frame = frame;
                // DDA emits duplicate frames even on a static desktop. No encoded
                // progress for ten seconds therefore means a stalled pipeline,
                // not an idle screen. WGC static-window behavior is different.
                if display_capture_stalled(display_capture, stalled_checks) {
                    eprintln!("[Snap] Restarting stalled display capture on the same GPU");
                    break;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        if !exited {
            let _ = control.write_all(b"q\n");
            drop(control);
            segment_exit_ok = wait_for_ffmpeg(&mut child);
            if !segment_exit_ok {
                segment_exit_status =
                    "FFmpeg crashed while finalizing the capture segment".to_string();
            }
        }
        last_diagnostics = stderr_reader.join().unwrap_or_default();
        let _ = progress_reader.join();
        total_frames = total_frames.saturating_add(progress.frame.load(Ordering::Relaxed));
        summary.media_seconds += progress.out_time_us.load(Ordering::Relaxed) as f64 / 1_000_000.0;
        if !segment_exit_status.is_empty() {
            if !last_diagnostics.is_empty() {
                last_diagnostics.push('\n');
            }
            last_diagnostics.push_str(&segment_exit_status);
        }
        match validate_capture_segment(&part) {
            Ok(()) => {
                if !segment_exit_ok {
                    eprintln!(
                        "[Snap] Encoder exited abnormally, but its fragmented segment is recoverable"
                    );
                }
                parts.push(part);
            }
            Err(error) => {
                eprintln!("[Snap] Discarding unusable capture segment: {error}");
                let _ = std::fs::remove_file(&part);
            }
        }
        if terminal_failure.is_some() {
            break;
        }
        if !is_recording.load(Ordering::Relaxed) {
            break;
        }
        part_index += 1;
        if paused_segment {
            while is_paused.load(Ordering::Acquire) && is_recording.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(10));
            }
            if !is_recording.load(Ordering::Relaxed) {
                break;
            }
            continue;
        }
        if should_exclude_encoder(display_capture, exited) {
            excluded_encoders.insert(encoder.to_string());
        }
        // Limit consecutive resets, not Alt-Tab operations across a long recording.
        if segment_started.elapsed() >= Duration::from_secs(30) {
            consecutive_failures = 0;
        }
        recovery_attempts += 1;
        consecutive_failures += 1;
        if consecutive_failures > 5 {
            terminal_failure = Some(format!(
                "Desktop capture could not recover after 5 display resets: {last_diagnostics}"
            ));
            break;
        }
        thread::sleep(Duration::from_millis(350));
    }

    crate::input_hook::mark_capture_end(total_frames, options.fps);
    finalize_capture_parts(&parts, output_path, &last_diagnostics, options)?;
    summary.encoded_frames = total_frames;
    summary.recovery_attempts = recovery_attempts;
    summary.interrupted = terminal_failure.is_some();
    crate::recording_health::write(output_path, &summary);
    for part in parts {
        let _ = std::fs::remove_file(part);
    }
    if let Some(error) = terminal_failure {
        return Err(error);
    }
    Ok(())
}

// Display duplication failures commonly belong to the target (Alt-Tab,
// resolution/HDR changes), rather than the hardware encoder.
fn display_capture_stalled(display_capture: bool, stalled_checks: u32) -> bool {
    display_capture && stalled_checks >= 2
}

fn should_exclude_encoder(display_capture: bool, exited: bool) -> bool {
    exited && !display_capture
}

struct CaptureProgress {
    frame: AtomicU64,
    out_time_us: AtomicU64,
}

struct SpawnedCapture {
    child: Child,
    control: ChildStdin,
    encoder: &'static str,
    encoded_timeline: Duration,
    progress: Arc<CaptureProgress>,
    progress_reader: thread::JoinHandle<()>,
    stderr_reader: thread::JoinHandle<String>,
}

fn spawn_gpu_capture(
    source: &str,
    adapter: Option<u32>,
    destination: &Path,
    options: RecordingOptions,
    gpu_vendor: GpuVendor,
    excluded_encoders: &HashSet<String>,
) -> std::result::Result<SpawnedCapture, String> {
    let result = spawn_gpu_capture_attempt(source, adapter, destination, options, gpu_vendor, excluded_encoders);
    match result {
        Err(error) if error.contains("[gpu-scaling]") => {
            if let Some(fallback) = compatible_scaling_source(source) {
                // Some drivers reject scale_d3d11's render-target/encoder
                // texture array. Preserve the exact DDA target and requested
                // dimensions using a bounded native resize. Encoding remains
                // hardware-only unless the user explicitly enabled x264.
                eprintln!("[Snap] GPU scaler unavailable; retrying hardware encoding with compatible frame transfer");
                spawn_gpu_capture_attempt(&fallback, adapter, destination, options, gpu_vendor, excluded_encoders)
            } else { Err(error) }
        }
        result => result,
    }
}

fn compatible_scaling_source(source: &str) -> Option<String> {
    let (capture, scale) = source.split_once(",scale_d3d11=width=")?;
    let (width, rest) = scale.split_once(":height=")?;
    let (height, _) = rest.split_once(":format=")?;
    let width = width.parse::<u32>().ok()?;
    let height = height.parse::<u32>().ok()?;
    Some(format!("{capture},hwdownload,format=bgra,scale=width={width}:height={height}:flags=fast_bilinear,format=nv12"))
}

fn spawn_gpu_capture_attempt(
    source: &str,
    adapter: Option<u32>,
    destination: &Path,
    options: RecordingOptions,
    gpu_vendor: GpuVendor,
    excluded_encoders: &HashSet<String>,
) -> std::result::Result<SpawnedCapture, String> {
    let destination = destination.to_string_lossy().to_string();
    // QSV requires a YUV texture, not the BGRA produced by Windows capture.
    let readback = source.contains("hwdownload");
    let qsv_source = if readback { source.to_string() } else {
        format!("{source},scale_d3d11=format=nv12,hwmap=derive_device=qsv,format=qsv")
    };
    let software_source = if readback { format!("{source},format=yuv420p") } else {
        let format = if source.ends_with("format=nv12") { "nv12" } else { "bgra" };
        format!("{source},hwdownload,format={format},format=yuv420p")
    };
    let bitrate = format!("{}M", options.bitrate_mbps);
    let maxrate = format!(
        "{}M",
        (options.bitrate_mbps * 5 / 4).max(options.bitrate_mbps + 1)
    );
    let bufsize = format!("{}M", (options.bitrate_mbps / 2).max(2));
    let gop = (options.fps * 2).to_string();
    let fps = options.fps.to_string();
    let live_software_threads = std::thread::available_parallelism()
        .map(|value| (value.get() / 2).clamp(1, 2))
        .unwrap_or(1)
        .to_string();
    let mut encoders: Vec<(&'static str, String, Vec<String>)> = vec![
        (
            "NVIDIA NVENC",
            source.to_string(),
            vec![
                "-c:v",
                "h264_nvenc",
                "-preset",
                "p1",
                "-tune",
                "ll",
                "-b:v",
                &bitrate,
                "-maxrate",
                &maxrate,
                "-bufsize",
                &bufsize,
                "-g",
                &gop,
                "-bf",
                "0",
                "-surfaces",
                "2",
                "-multipass",
                "disabled",
                "-delay",
                "0",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
        ),
        (
            "AMD AMF",
            source.to_string(),
            vec![
                "-c:v",
                "h264_amf",
                "-usage",
                "lowlatency",
                "-quality",
                "speed",
                "-b:v",
                &bitrate,
                "-maxrate",
                &maxrate,
                "-bufsize",
                &bufsize,
                "-g",
                &gop,
                "-bf",
                "0",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
        ),
        (
            "Intel Quick Sync",
            qsv_source,
            vec![
                "-c:v",
                "h264_qsv",
                "-preset",
                "veryfast",
                "-b:v",
                &bitrate,
                "-maxrate",
                &maxrate,
                "-bufsize",
                &bufsize,
                "-g",
                &gop,
                "-bf",
                "0",
                "-async_depth",
                "1",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
        ),
        (
            "Media Foundation hardware",
            source.to_string(),
            vec![
                "-c:v",
                "h264_mf",
                "-hw_encoding",
                "1",
                "-scenario",
                "display_remoting",
                "-rate_control",
                "cbr",
                "-b:v",
                &bitrate,
                "-maxrate",
                &maxrate,
                "-bufsize",
                &bufsize,
                "-g",
                &gop,
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
        ),
    ];
    if options.allow_software_encoder {
        encoders.push((
            "x264 compatibility fallback",
            software_source,
            vec![
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-b:v",
                &bitrate,
                "-maxrate",
                &maxrate,
                "-bufsize",
                &bufsize,
                "-g",
                &gop,
                "-bf",
                "0",
                "-threads",
                &live_software_threads,
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
        ));
    }
    encoders.sort_by_key(|(name, _, _)| gpu_vendor.encoder_rank(name));
    let mut failures = Vec::new();
    for (name, capture_filter, codec) in encoders {
        if excluded_encoders.contains(name) {
            continue;
        }
        let mut command = recording_command("ffmpeg");
        command.args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostats",
            "-stats_period",
            "0.25",
            "-progress",
            "pipe:1",
            "-filter_threads",
            "1",
            "-filter_complex_threads",
            "1",
        ]);
        // Never let a slow encoder build an unbounded queue of D3D11
        // textures. A small live queue absorbs normal scheduling jitter but
        // releases capture surfaces quickly enough for browsers and games to
        // keep presenting frames on the same adapter. Older FFmpeg builds did
        // not expose this guard, so keep the hardware path compatible with
        // them rather than turning a performance safeguard into a startup
        // failure.
        if capture_features()?.bounded_queue {
            command.args(["-filter_buffered_frames", "4"]);
        }
        if let Some(adapter) = adapter {
            command.args(["-init_hw_device", &format!("d3d11va=snap_capture:{adapter}"), "-filter_hw_device", "snap_capture"]);
        }
        command.args(["-filter_complex", &capture_filter]);
        // Write independently decodable MP4 fragments as recording proceeds.
        // A normal MP4 stores its `moov` index only during clean shutdown, so
        // a driver/FFmpeg access violation at Stop turns the entire recording
        // into an unreadable file. Fragmented MP4 keeps its initialization
        // metadata at the front and limits a crash to at most the current GOP.
        command.args(&codec).args([
            "-r",
            &fps,
            "-fps_mode",
            "cfr",
            "-movflags",
            RESILIENT_MP4_MOVFLAGS,
            "-frag_duration",
            "250000",
            "-flush_packets",
            "1",
            &destination,
        ]);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        match spawn_recording_child(&mut command) {
          Ok(mut child) => {
            let stderr = child.stderr.take();
            let stderr_reader =
                thread::spawn(move || stderr.map(read_diagnostics).unwrap_or_default());
            let Some(stdout) = child.stdout.take() else {
                let _ = child.kill();
                let _ = child.wait();
                failures.push(format!("{name}: capture progress pipe unavailable"));
                let _ = stderr_reader.join();
                continue;
            };
            let (first_frame_tx, first_frame_rx) = std::sync::mpsc::sync_channel(1);
            let progress = Arc::new(CaptureProgress {
                frame: AtomicU64::new(0),
                out_time_us: AtomicU64::new(0),
            });
            let reported_progress = progress.clone();
            let progress_reader = thread::spawn(move || {
                let mut frame = 0u64;
                let mut out_time_us = 0u64;
                let mut reported = false;
                for line in BufReader::new(stdout).lines().map_while(|line| line.ok()) {
                    if let Some(media_time) =
                        parse_gpu_progress_line(&line, &mut frame, &mut out_time_us)
                    {
                        reported_progress.frame.store(frame, Ordering::Relaxed);
                        reported_progress
                            .out_time_us
                            .store(out_time_us, Ordering::Relaxed);
                        if !reported {
                            let _ = first_frame_tx.send(media_time);
                            reported = true;
                        }
                    }
                }
            });

            let startup = Instant::now();
            let mut first_progress = None;
            while startup.elapsed() < Duration::from_secs(4) {
                if !matches!(child.try_wait(), Ok(None)) { break; }
                if first_progress.is_none() { first_progress = first_frame_rx.try_recv().ok(); }
                // `frame` alone counts frames submitted to the encoder, even
                // if it has emitted no packets. Wait for live media on disk.
                if capture_has_media(progress.frame.load(Ordering::Relaxed),
                    progress.out_time_us.load(Ordering::Relaxed),
                    std::fs::metadata(&destination).map(|m| m.len()).unwrap_or(0)) {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            let ready = first_progress.filter(|_| capture_has_media(progress.frame.load(Ordering::Relaxed),
                progress.out_time_us.load(Ordering::Relaxed), std::fs::metadata(&destination).map(|m| m.len()).unwrap_or(0)))
                .map(|_| Duration::from_micros(progress.out_time_us.load(Ordering::Relaxed)));
            match ready {
                Some(encoded_timeline) if matches!(child.try_wait(), Ok(None)) => {
                    let Some(stdin) = child.stdin.take() else {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = progress_reader.join();
                        let _ = stderr_reader.join();
                        continue;
                    };
                    return Ok(SpawnedCapture {
                        child,
                        control: stdin,
                        encoder: name,
                        encoded_timeline,
                        progress,
                        progress_reader,
                        stderr_reader,
                    });
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = progress_reader.join();
                    let diagnostics = stderr_reader.join().unwrap_or_default();
                    failures.push(format!("{name}: {}", if diagnostics.trim().is_empty() { "No frames received from the capture target" } else { diagnostics.trim() }));
                    // A shared input-filter failure is identical for every
                    // codec. Retry compatible resizing once, instead of
                    // opening all vendor devices against the same bad graph.
                    if source.contains("scale_d3d11=width=") && diagnostics.contains("Could not create the texture") { break; }
                }
            }
          }
          Err(error) => failures.push(format!("[capture-process] {name}: {error}")),
        }
    }
    let diagnostics = failures.join("\n");
    let category = if source.contains("scale_d3d11")
        && (diagnostics.to_lowercase().contains("texture") || diagnostics.to_lowercase().contains("scale_d3d11")) {
        "[gpu-scaling]"
    } else if failures.iter().all(|failure| failure.starts_with("[capture-process]")) && !failures.is_empty() {
        "[capture-process]"
    } else {
        "[capture-start]"
    };
    Err(format!("{category} Desktop capture could not start. Encoder attempt diagnostics:\n{diagnostics}"))
}

fn capture_has_media(frames: u64, time_us: u64, bytes: u64) -> bool {
    frames >= 2 && time_us > 0 && bytes > 1_024
}

/// Parse one `-progress pipe:1` line. A progress block is complete only when
/// its `progress=` marker arrives, so `frame` and `out_time_us` always describe
/// the same encoded point. The returned media duration lets the caller derive
/// first-frame wall time even if FFmpeg reports progress slightly later.
fn read_diagnostics(mut stream: impl Read) -> String {
    // Keep draining even after the limit: a full stderr pipe stalls encoding.
    const LIMIT: usize = 64 * 1024;
    let mut tail = Vec::with_capacity(LIMIT);
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => {
                let excess = (tail.len() + count).saturating_sub(LIMIT);
                tail.drain(..excess);
                tail.extend_from_slice(&chunk[..count]);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&tail).into_owned()
}

fn parse_gpu_progress_line(line: &str, frame: &mut u64, out_time_us: &mut u64) -> Option<Duration> {
    let (key, value) = line.trim().split_once('=')?;
    match key {
        "frame" => *frame = value.parse().unwrap_or(*frame),
        "out_time_us" | "out_time_ms" => {
            *out_time_us = value.parse::<i64>().unwrap_or(0).max(0) as u64;
        }
        "progress" if *frame > 0 => return Some(Duration::from_micros(*out_time_us)),
        _ => {}
    }
    None
}

fn validate_capture_segment(path: &Path) -> std::result::Result<(), String> {
    let size = std::fs::metadata(path)
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    if size <= 1_024 {
        return Err(format!(
            "{} is empty or header-only ({size} bytes)",
            path.display()
        ));
    }
    // Size alone is not evidence of a usable MP4: a non-fragmented file can
    // contain megabytes of encoded frames but no `moov` atom after a crash.
    // Ask ffprobe for the first video packet before admitting this part into
    // the recovery/remux pipeline.
    let probe = background_command("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-read_intervals",
            "%+#1",
            "-show_entries",
            "packet=pts_time",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output()
        .map_err(|error| format!("Unable to validate {}: {error}", path.display()))?;
    let packet = String::from_utf8_lossy(&probe.stdout);
    if !probe.status.success() || packet.trim().is_empty() {
        return Err(format!(
            "{} contains no readable video packet: {}",
            path.display(),
            String::from_utf8_lossy(&probe.stderr).trim()
        ));
    }
    Ok(())
}

fn capture_parts_are_cfr(parts: &[std::path::PathBuf], fps: u32) -> bool {
    let expected = 1.0 / fps.max(1) as f64;
    parts.iter().all(|path| {
        let Ok(output) = background_command("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-read_intervals",
                "%+#120",
                "-show_entries",
                "packet=duration_time",
                "-of",
                "csv=p=0",
            ])
            .arg(path)
            .output()
        else {
            return false;
        };
        let durations = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.trim().parse::<f64>().ok())
            .collect::<Vec<_>>();
        output.status.success()
            && durations.len() >= 2
            && durations
                .iter()
                .all(|duration| (*duration - expected).abs() <= 0.0025)
    })
}

fn finalize_capture_parts(
    parts: &[std::path::PathBuf],
    output_path: &Path,
    diagnostics: &str,
    options: RecordingOptions,
) -> std::result::Result<(), String> {
    if parts.is_empty() {
        return Err(format!(
            "[capture-empty] Desktop capture produced no usable video: {diagnostics}"
        ));
    }
    let list_path = if parts.len() > 1 {
        let path = output_path.with_extension("capture-parts.txt");
        let list = parts
            .iter()
            .map(|path| format!("file '{}'", path.to_string_lossy().replace('\'', "'\\''")))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&path, list)
            .map_err(|error| format!("Unable to prepare recovered recording: {error}"))?;
        Some(path)
    } else {
        None
    };

    // New recordings are paced to CFR during capture. In the normal case the
    // editor-ready file therefore needs only a fast stream copy, not a second
    // full decode/encode pass. This makes Stop nearly instant and avoids a
    // post-recording CPU/GPU spike. Older/recovered VFR fragments continue to
    // use the compatibility conversion below.
    if capture_parts_are_cfr(parts, options.fps) {
        let _ = std::fs::remove_file(output_path);
        let mut command = recording_command("ffmpeg");
        command.args(["-y", "-hide_banner", "-loglevel", "error"]);
        if let Some(path) = &list_path {
            command
                .args(["-f", "concat", "-safe", "0", "-fflags", "+genpts", "-i"])
                .arg(path);
        } else {
            command.args(["-fflags", "+genpts", "-i"]).arg(&parts[0]);
        }
        let timescale = if options.fps == 60 {
            "60000"
        } else if options.fps == 24 {
            "24000"
        } else {
            "30000"
        };
        let output = command
            .args([
                "-map",
                "0:v:0",
                "-an",
                "-c:v",
                "copy",
                "-video_track_timescale",
                timescale,
                "-avoid_negative_ts",
                "make_zero",
                "-movflags",
                EDITOR_READY_MOVFLAGS,
            ])
            .arg(output_path)
            .output();
        if let Ok(output) = output {
            if output.status.success() && validate_output(output_path, true, diagnostics).is_ok() {
                if let Some(path) = &list_path {
                    let _ = std::fs::remove_file(path);
                }
                eprintln!("[Snap] Editor-ready CFR video prepared with a zero-load stream copy");
                return Ok(());
            }
        }
    }

    // This compatibility path handles older VFR fragments and unusual driver
    // output whose packet timing was not uniform enough for the stream-copy
    // path above. Convert it to constant-frame-rate, fast-start video at the
    // requested FPS so WebView2 playback remains stable.
    let bitrate = format!("{}M", options.bitrate_mbps);
    let maxrate = format!(
        "{}M",
        (options.bitrate_mbps * 4 / 3).max(options.bitrate_mbps + 1)
    );
    let bufsize = format!("{}M", options.bitrate_mbps.max(4));
    let gop = (options.fps * 2).to_string();
    let software_threads = std::thread::available_parallelism()
        .map(|value| (value.get() / 2).clamp(1, 4))
        .unwrap_or(2)
        .to_string();
    let codecs: Vec<(&str, Vec<String>)> = vec![
        (
            "NVENC",
            vec![
                "-c:v",
                "h264_nvenc",
                "-preset",
                "p3",
                "-tune",
                "hq",
                "-b:v",
                &bitrate,
                "-maxrate",
                &maxrate,
                "-bufsize",
                &bufsize,
                "-g",
                &gop,
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
        ),
        (
            "AMD AMF",
            vec![
                "-c:v", "h264_amf", "-quality", "speed", "-b:v", &bitrate, "-maxrate", &maxrate,
                "-bufsize", &bufsize, "-g", &gop,
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
        ),
        (
            "Intel Quick Sync",
            vec![
                "-c:v", "h264_qsv", "-preset", "veryfast", "-b:v", &bitrate, "-maxrate", &maxrate,
                "-bufsize", &bufsize, "-g", &gop,
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
        ),
        (
            "Media Foundation",
            vec![
                "-c:v",
                "h264_mf",
                "-hw_encoding",
                "1",
                "-b:v",
                &bitrate,
                "-g",
                &gop,
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
        ),
        (
            "software fallback",
            vec![
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-b:v",
                &bitrate,
                "-maxrate",
                &maxrate,
                "-bufsize",
                &bufsize,
                "-threads",
                &software_threads,
                "-g",
                &gop,
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
        ),
    ];
    let mut attempts = Vec::new();
    for (label, codec) in codecs {
        let _ = std::fs::remove_file(output_path);
        // Finalization can still be substantial on long recordings. Keep it
        // below normal priority so browsers, games, and the editor remain
        // responsive while the resilient fragments are converted to CFR.
        let mut command = recording_command("ffmpeg");
        command.args(["-y", "-hide_banner", "-loglevel", "error"]);
        if let Some(path) = &list_path {
            command
                .args(["-f", "concat", "-safe", "0", "-fflags", "+genpts", "-i"])
                .arg(path);
        } else {
            command.args(["-fflags", "+genpts", "-i"]).arg(&parts[0]);
        }
        let fps_filter = editor_ready_fps_filter(options.fps);
        command
            .args(["-map", "0:v:0", "-an", "-vf", &fps_filter])
            .args(&codec)
            .args([
                "-pix_fmt",
                "yuv420p",
                "-fps_mode",
                "cfr",
                "-video_track_timescale",
                if options.fps == 60 {
                    "60000"
                } else if options.fps == 24 {
                    "24000"
                } else {
                    "30000"
                },
                "-avoid_negative_ts",
                "make_zero",
                "-movflags",
                EDITOR_READY_MOVFLAGS,
            ])
            .arg(output_path);
        match command.output() {
            Ok(output) if output.status.success() => {
                match validate_output(output_path, true, diagnostics) {
                    Ok(()) => {
                        if let Some(path) = &list_path {
                            let _ = std::fs::remove_file(path);
                        }
                        eprintln!("[Snap] Editor-ready CFR video prepared with {label}");
                        return Ok(());
                    }
                    Err(error) => attempts.push(format!("{label}: {error}")),
                }
            }
            Ok(output) => attempts.push(format!(
                "{label}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )),
            Err(error) => attempts.push(format!("{label}: {error}")),
        }
    }
    if let Some(path) = &list_path {
        let _ = std::fs::remove_file(path);
    }
    Err(format!(
        "[capture-save] Unable to prepare smooth editor playback: {}",
        attempts.join("; ")
    ))
}

/// Assemble fragmented MP4 parts left by a process crash or power loss. The
/// fragments are intentionally written beside the final MP4 so recovery does
/// not depend on the hidden project-data folder remaining intact.
pub(crate) fn recover_capture_parts(output_path: &Path) -> std::result::Result<bool, String> {
    let parent = output_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = output_path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy();
    let prefix = format!("{stem}.capture-part-");
    let mut parts = std::fs::read_dir(parent)
        .map_err(|error| format!("Unable to scan capture fragments: {error}"))?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            let index = name
                .strip_prefix(&prefix)?
                .strip_suffix(".mp4")?
                .parse::<usize>()
                .ok()?;
            Some((index, entry.path()))
        })
        .collect::<Vec<_>>();
    parts.sort_by_key(|(index, _)| *index);
    let usable = parts
        .into_iter()
        .filter_map(|(_, path)| validate_capture_segment(&path).ok().map(|_| path))
        .collect::<Vec<_>>();
    if usable.is_empty() {
        return Ok(false);
    }
    let recovered_fps = background_command("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=avg_frame_rate",
            "-of",
            "default=nw=1:nk=1",
        ])
        .arg(&usable[0])
        .output()
        .ok()
        .and_then(|output| {
            let value = String::from_utf8_lossy(&output.stdout);
            let (numerator, denominator) = value.trim().split_once('/')?;
            let fps = numerator.parse::<f64>().ok()? / denominator.parse::<f64>().ok()?.max(1.0);
            Some(if fps >= 45.0 { 60 } else { 30 })
        })
        .unwrap_or(30);
    let recovery_options = RecordingOptions {
        fps: recovered_fps,
        ..RecordingOptions::default()
    };
    finalize_capture_parts(
        &usable,
        output_path,
        "Recovered after an interrupted Snap session",
        recovery_options,
    )?;
    for part in usable {
        let _ = std::fs::remove_file(part);
    }
    Ok(true)
}

// ── FFmpeg lifecycle ─────────────────────────────────────────────────────────

fn wait_for_ffmpeg(child: &mut Child) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    eprintln!("[Snap] FFmpeg exited OK");
                } else {
                    eprintln!("[Snap] FFmpeg exited non-zero: {status}");
                }
                return status.success();
            }
            Ok(None) => {
                if Instant::now() > deadline {
                    eprintln!("[Snap] TIMEOUT: FFmpeg did not exit within 10s, killing");
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                eprintln!("[Snap] FFmpeg wait error: {e}");
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

fn validate_output(path: &std::path::Path, ffmpeg_ok: bool, stderr: &str) -> Result<()> {
    let exists = path.exists();
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);

    eprintln!(
        "[Snap] Output file check: exists={exists}, size={size} bytes, ffmpeg_ok={ffmpeg_ok}"
    );

    if !exists {
        return Err(Error::new(
            E_FAIL,
            format!(
                "FFmpeg reported success but output file does not exist: {}\nFFmpeg stderr:\n{stderr}",
                path.display()
            ),
        ));
    }

    if size == 0 {
        return Err(Error::new(
            E_FAIL,
            format!(
                "Output file is empty (0 bytes): {}\nFFmpeg stderr:\n{stderr}",
                path.display()
            ),
        ));
    }

    if !ffmpeg_ok {
        return Err(Error::new(
            E_FAIL,
            format!(
                "FFmpeg exited with non-zero status. Output file exists ({size} bytes) but may be incomplete: {}\nFFmpeg stderr:\n{stderr}",
                path.display()
            ),
        ));
    }

    eprintln!(
        "[Snap] Output validated OK: {} ({size} bytes)",
        path.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        constrained_size, duplication_source, editor_ready_fps_filter, gfxcapture_region_source, gfxcapture_source,
        parse_gpu_progress_line, validate_capture_segment, CropRect, GpuVendor, RecordingOptions,
        EDITOR_READY_MOVFLAGS, RESILIENT_MP4_MOVFLAGS,
    };

    #[test]
    #[ignore = "Live desktop test: creates an animated fixture, records all three modes, pauses/resumes and validates saved media"]
    fn desktop_recording_round_trip() {
        use super::*;
        let fixture_running = Arc::new(AtomicBool::new(true));
        let running = fixture_running.clone();
        let animate = Arc::new(AtomicBool::new(true));
        let fixture_animate = animate.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let fixture = thread::spawn(move || unsafe {
            let window = CreateWindowExW(WINDOW_EX_STYLE::default(), w!("STATIC"), w!("Snap capture test"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE, 100, 100, 960, 540, None, None, None, None).unwrap();
            sender.send(window.0 as usize).unwrap();
            let mut message = MSG::default();
            let mut tick = 0;
            while running.load(Ordering::Relaxed) {
                while PeekMessageW(&mut message, Some(window), 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
                if fixture_animate.load(Ordering::Relaxed) {
                    let title = HSTRING::from(format!("Snap capture test — frame {tick}"));
                    let _ = SetWindowTextW(window, &title);
                }
                tick += 1;
                thread::sleep(Duration::from_millis(100));
            }
            let _ = DestroyWindow(window);
        });
        let hwnd = receiver.recv_timeout(Duration::from_secs(5)).unwrap();
        let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().join("test-results/recorder-native");
        std::fs::create_dir_all(&directory).unwrap();
        let result = std::panic::catch_unwind(|| {
            let mut targets = Vec::new();
            enumerate_monitors(&mut targets).unwrap();
            let monitor = &targets[0];
            let bounds = get_target_bounds(monitor.id.clone()).unwrap();
            for (mode, target, region) in [
                ("display", monitor.id.clone(), None),
                ("region", monitor.id.clone(), Some(CaptureRegion { x: bounds.x + 50, y: bounds.y + 50, w: 800, h: 450 })),
                ("window", format!("window:{hwnd}"), None),
            ] {
                let path = directory.join(format!("{mode}.mp4"));
                let _ = std::fs::remove_file(&path);
                let options = RecordingOptions::default();
                let start = Instant::now();
                start_recording_blocking(target, path.to_string_lossy().into_owned(), region, Some(options)).unwrap();
                println!("{mode}: startup {:.2}s", start.elapsed().as_secs_f64());
                thread::sleep(Duration::from_secs(4));
                set_paused(true).unwrap();
                thread::sleep(Duration::from_secs(1));
                set_paused(false).unwrap();
                // No repaints: the old FFmpeg produced no packets here and
                // could not stop. The fixed engine must keep pacing frames.
                animate.store(false, Ordering::Relaxed);
                thread::sleep(Duration::from_secs(3));
                let stop = Instant::now();
                tauri::async_runtime::block_on(stop_recording()).unwrap();
                println!("{mode}: stop {:.2}s", stop.elapsed().as_secs_f64());
                validate_capture_segment(&path).unwrap();
                assert!(capture_parts_are_cfr(&[path], options.fps));
                animate.store(true, Ordering::Relaxed);
            }
        });
        if result.is_err() { let _ = tauri::async_runtime::block_on(stop_recording()); }
        fixture_running.store(false, Ordering::Relaxed);
        fixture.join().unwrap();
        if let Err(error) = result { std::panic::resume_unwind(error); }
    }

    #[test]
    #[ignore = "Live desktop: exercises NV12 GPU resizing, Media Foundation and explicitly enabled CPU recording"]
    fn desktop_encoder_compatibility() {
        use super::*;
        let mut targets = Vec::new();
        enumerate_monitors(&mut targets).unwrap();
        let target = &targets[0];
        let bounds = get_target_bounds(target.id.clone()).unwrap();
        let (adapter, output) = duplication_target(&target.id).unwrap();
        let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().join("test-results/recorder-native");
        std::fs::create_dir_all(&directory).unwrap();
        for (mode, excluded, software) in [
            ("scaled-hardware", vec![], false),
            ("media-foundation", vec!["NVIDIA NVENC", "AMD AMF", "Intel Quick Sync"], false),
            ("cpu-opt-in", vec!["NVIDIA NVENC", "AMD AMF", "Intel Quick Sync", "Media Foundation hardware"], true),
        ] {
            let options = RecordingOptions { fps: 24, max_width: Some(1280), max_height: Some(720), allow_software_encoder: software, ..RecordingOptions::default() };
            let source = duplication_source(output, bounds.w as u32, bounds.h as u32, options);
            let path = directory.join(format!("{mode}.mp4"));
            let exclusions = excluded.into_iter().map(str::to_string).collect();
            let start = Instant::now();
            let mut capture = spawn_gpu_capture(&source, Some(adapter), &path, options, target_gpu_vendor(&target.id), &exclusions).unwrap();
            println!("{mode}: {} startup {:.2}s", capture.encoder, start.elapsed().as_secs_f64());
            thread::sleep(Duration::from_secs(3));
            assert!(capture.progress.frame.load(Ordering::Relaxed) >= 60);
            let _ = capture.control.write_all(b"q\n");
            drop(capture.control);
            let clean = wait_for_ffmpeg(&mut capture.child);
            let _ = capture.progress_reader.join();
            let diagnostics = capture.stderr_reader.join().unwrap();
            assert!(clean, "{mode}: {diagnostics}");
            validate_capture_segment(&path).unwrap();
            let mut probe = background_command("ffprobe");
            probe.args(["-v", "error", "-show_entries", "stream=width,height", "-of", "csv=p=0"]).arg(&path);
            let dimensions = crate::process::probe_output(probe).unwrap();
            assert_eq!(String::from_utf8_lossy(&dimensions.stdout).trim(), "1280,720");
        }
    }

    #[test]
    fn startup_rejects_submitted_frames_without_written_video() {
        assert!(!super::capture_has_media(120, 2_000_000, 28));
        assert!(!super::capture_has_media(0, 0, 50_000));
        assert!(super::capture_has_media(8, 250_000, 4_000));
    }

    #[test]
    fn automatic_profile_leaves_headroom_on_shared_and_discrete_gpus() {
        use super::*;
        for (memory, expected, bitrate) in [(0, (1280, 720), 6), (8 * 1024 * 1024 * 1024, (1920, 1080), 10)] {
            let options = automatic_options(GpuCapability { vendor: GpuVendor::Intel, dedicated_video_memory: memory }, 3840, 2160);
            assert_eq!(constrained_size(3840, 2160, options), expected);
            assert_eq!(options.fps, 30);
            assert_eq!(options.bitrate_mbps, bitrate);
            assert!(!options.allow_software_encoder);
        }
    }

    #[test]
    fn display_stall_recovery_distinguishes_static_windows() {
        assert!(!super::display_capture_stalled(true, 1));
        assert!(super::display_capture_stalled(true, 2));
        assert!(!super::display_capture_stalled(false, 20));
    }

    #[test]
    fn display_resets_do_not_exhaust_hardware_encoders() {
        for _ in 0..5 {
            assert!(!super::should_exclude_encoder(true, true));
        }
        assert!(super::should_exclude_encoder(false, true));
        assert!(!super::should_exclude_encoder(false, false));
    }

    #[test]
    #[ignore = "Requires Apex Legends running; verifies protection or captures a short test"]
    fn apex_window_respects_capture_protection() {
        use std::io::Write;
        let mut targets = Vec::new();
        super::enumerate_windows(&mut targets);
        let target = targets.iter().find(|t| t.name.contains("Apex Legends")).expect("Apex Legends is not running");
        let window = super::hwnd_from_id(&target.id).unwrap();
        let mut affinity = 0u32;
        let affinity_result = unsafe { super::GetWindowDisplayAffinity(window, &mut affinity) };
        println!("Apex state: visible={}, minimized={}, foreground={}, affinity={affinity}, affinity_query={affinity_result:?}, bounds={:?}", unsafe { super::IsWindowVisible(window).as_bool() }, unsafe { super::IsIconic(window).as_bool() }, unsafe { super::GetForegroundWindow() == window }, super::get_target_bounds(target.id.clone()).map(|b| (b.x,b.y,b.w,b.h)));
        if affinity_result.is_ok() && super::capture_affinity_blocks_recording(affinity) {
            assert!(super::prepare_window_capture(&target.id).unwrap_err().contains("[capture-protected]"));
            return;
        }
        super::prepare_window_capture(&target.id).unwrap();
        let options = quality_options();
        let (source, _) = super::gfxcapture_source(&target.id, None, options).unwrap();
        let destination = std::env::temp_dir().join(format!("snap-apex-test-{}.mp4", std::process::id()));
        let mut capture = super::spawn_gpu_capture(&source, None, &destination, options, GpuVendor::Nvidia, &std::collections::HashSet::new()).unwrap();
        capture.control.write_all(b"q\n").unwrap();
        let start = std::time::Instant::now();
        while capture.child.try_wait().unwrap().is_none() {
            if start.elapsed() > Duration::from_secs(10) { let _ = capture.child.kill(); break; }
            std::thread::sleep(Duration::from_millis(20));
        }
        let status = capture.child.wait().unwrap();
        capture.progress_reader.join().unwrap();
        let diagnostic = capture.stderr_reader.join().unwrap();
        let valid = validate_capture_segment(&destination);
        if valid.is_ok() {
            let proof = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().join("test-results/apex-window-capture.png");
            std::fs::create_dir_all(proof.parent().unwrap()).unwrap();
            let result = crate::process::background_command("ffmpeg").args(["-y", "-v", "error", "-i"]).arg(&destination).args(["-frames:v", "1"]).arg(proof).status().unwrap();
            assert!(result.success());
        }
        let _ = std::fs::remove_file(&destination);
        assert!(status.success(), "{diagnostic}");
        valid.unwrap();
    }

    #[test]
    #[ignore = "Requires visible external windows and FFmpeg WGC capture"]
    fn picker_preview_returns_a_real_jpeg() {
        let mut targets = Vec::new();
        super::enumerate_windows(&mut targets);
        let target = targets.iter().filter(|target| target.name != "Snap" && target.name != "Settings").find(|target| super::hwnd_from_id(&target.id).is_some_and(|window| unsafe { super::IsWindowVisible(window).as_bool() && !super::IsIconic(window).as_bool() } && !super::window_capture_protected(window))).expect("No visible capturable window available");
        let bytes = tauri::async_runtime::block_on(super::window_preview(target.id.clone())).unwrap().expect("No window preview received");
        assert!(bytes.starts_with(&[0xff, 0xd8]));
        assert!(bytes.len() < 256 * 1024);
        std::fs::write(std::env::temp_dir().join("snap-picker-native-proof.jpg"), &bytes).unwrap();
    }

    #[test]
    fn capture_protection_is_not_treated_as_an_encoder_failure() {
        assert!(!super::capture_affinity_blocks_recording(0));
        assert!(super::capture_affinity_blocks_recording(1));
        assert!(super::capture_affinity_blocks_recording(0x11));
    }

    #[test]
    #[ignore = "Requires an unlocked Windows desktop and a hardware encoder"]
    fn recording_startup_uses_real_encoder_and_protected_process() {
        let mut targets = Vec::new();
        super::enumerate_monitors(&mut targets).unwrap();
        let target = targets.iter().find(|t| t.target_type == "monitor").unwrap();
        let (adapter, output) = super::duplication_target(&target.id).unwrap();
        let bounds = super::get_target_bounds(target.id.clone()).unwrap();
        let options = quality_options();
        let source = duplication_source(output, bounds.w as u32, bounds.h as u32, options);
        let destination = std::env::temp_dir().join(format!("snap-startup-test-{}.mp4", std::process::id()));
        let mut capture = super::spawn_gpu_capture(&source, Some(adapter), &destination, options, GpuVendor::Nvidia, &std::collections::HashSet::new()).unwrap();
        use std::io::Write;
        capture.control.write_all(b"q\n").unwrap();
        let start = std::time::Instant::now();
        while capture.child.try_wait().unwrap().is_none() {
            if start.elapsed() > Duration::from_secs(10) { let _ = capture.child.kill(); break; }
            std::thread::sleep(Duration::from_millis(20));
        }
        let status = capture.child.wait().unwrap();
        capture.progress_reader.join().unwrap();
        let diagnostic = capture.stderr_reader.join().unwrap();
        let valid = validate_capture_segment(&destination);
        let _ = std::fs::remove_file(&destination);
        assert!(status.success(), "{diagnostic}");
        valid.unwrap();
    }

    #[test]
    #[ignore = "Requires an unlocked Windows desktop, FFmpeg and an NVIDIA hardware encoder"]
    fn game_display_encodes_with_real_gpu_capture() {
        let mut targets=Vec::new();
        super::enumerate_monitors(&mut targets).unwrap();
        let target=targets.iter().find(|t|t.target_type=="monitor").expect("No connected display");
        let (adapter,output)=super::duplication_target(&target.id).unwrap();
        let bounds=super::get_target_bounds(target.id.clone()).unwrap();
        let source=duplication_source(output,bounds.w as u32,bounds.h as u32,quality_options());
        let mut child=crate::process::background_command("ffmpeg").args(["-hide_banner","-v","error","-init_hw_device",&format!("d3d11va=snap_capture:{adapter}"),"-filter_hw_device","snap_capture","-filter_complex",&source,"-frames:v","10","-an","-r","30","-fps_mode","cfr","-c:v","h264_nvenc","-preset","p1","-f","null","NUL"]).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped()).spawn().unwrap();
        let start=std::time::Instant::now();
        while child.try_wait().unwrap().is_none() {
            if start.elapsed()>Duration::from_secs(15) {let _=child.kill();let _=child.wait();panic!("GPU display capture timed out");}
            std::thread::sleep(Duration::from_millis(20));
        }
        let result=child.wait_with_output().unwrap();
        assert!(result.status.success(),"{}",String::from_utf8_lossy(&result.stderr));
    }

    #[test]
    fn game_display_source_keeps_scaling_and_capture_on_gpu() {
        let source=duplication_source(2,3840,2160,RecordingOptions::default());
        assert!(source.starts_with("ddagrab=output_idx=2:framerate=30:draw_mouse=0:"));
        assert!(!source.contains("scale_d3d11"));
        assert!(!source.contains("hwdownload"));
        let native=duplication_source(0,1280,720,quality_options());
        assert!(!native.contains("scale_d3d11"));
        assert!(!duplication_source(0,1920,1080,RecordingOptions::default()).contains("scale_d3d11"));
    }

    #[test]
    fn diagnostics_are_drained_and_memory_is_bounded() {
        let mut bytes = vec![b'x'; 200_000];
        bytes.extend_from_slice(b"last driver error");
        let mut source = std::io::Cursor::new(bytes);
        let result = super::read_diagnostics(&mut source);
        assert_eq!(result.len(), 64 * 1024);
        assert!(result.ends_with("last driver error"));
        assert_eq!(source.position(), source.get_ref().len() as u64);
    }

    #[test]
    fn default_capture_never_silently_uses_the_cpu_encoder() {
        assert!(
            !RecordingOptions::default()
                .sanitized()
                .allow_software_encoder
        );
    }

    #[test]
    fn live_capture_prefers_the_capture_adapters_encoder() {
        assert!(
            GpuVendor::Nvidia.encoder_rank("Media Foundation hardware")
                > GpuVendor::Nvidia.encoder_rank("NVIDIA NVENC")
        );
        assert!(
            GpuVendor::Intel.encoder_rank("Media Foundation hardware")
                > GpuVendor::Intel.encoder_rank("Intel Quick Sync")
        );
    }

    fn quality_options() -> RecordingOptions {
        RecordingOptions {
            fps: 60,
            bitrate_mbps: 12,
            max_width: None,
            max_height: None,
            allow_software_encoder: false,
        }
    }

    #[test]
    fn window_gpu_source_targets_the_exact_hwnd_without_cursor_or_border() {
        let (source, label) = gfxcapture_source("window:12345", None, quality_options()).unwrap();
        assert_eq!(label, "window");
        assert!(source.starts_with("gfxcapture=hwnd=12345:"));
        assert!(source.contains("capture_cursor=0"));
        assert!(source.contains("display_border=0"));
        assert!(source.contains("width=1920:height=1080"));
    }

    #[test]
    fn region_gpu_source_converts_the_rectangle_to_edge_crops() {
        let source = gfxcapture_region_source(
            88,
            CropRect {
                x: 100,
                y: 50,
                w: 1280,
                h: 720,
            },
            1920,
            1080,
            quality_options(),
        );
        assert!(source.contains("hmonitor=88"));
        assert!(source.contains("crop_left=100"));
        assert!(source.contains("crop_top=50"));
        assert!(source.contains("crop_right=540"));
        assert!(source.contains("crop_bottom=310"));
    }

    #[test]
    fn wgc_monitor_source_uses_the_explicit_monitor_handle() {
        let (source, label) = gfxcapture_source("monitor:88", None, quality_options()).unwrap();
        assert_eq!(label, "full display");
        assert!(source.starts_with("gfxcapture=hmonitor=88:"));
        assert!(source.contains("max_framerate=60"));
        assert!(source.contains("capture_cursor=0"));
    }

    #[test]
    fn gpu_segments_publish_recoverable_fragment_metadata_up_front() {
        assert!(RESILIENT_MP4_MOVFLAGS.contains("frag_keyframe"));
        assert!(RESILIENT_MP4_MOVFLAGS.contains("empty_moov"));
        assert!(RESILIENT_MP4_MOVFLAGS.contains("default_base_moof"));
    }

    #[test]
    fn editor_ready_video_uses_constant_frame_rate_and_fast_start() {
        let filter = editor_ready_fps_filter(60);
        assert!(filter.contains("fps=60"));
        assert!(filter.contains("start_time=0"));
        assert_eq!(EDITOR_READY_MOVFLAGS, "+faststart");
    }

    #[test]
    fn native_quality_retains_pixels_and_manual_limits_preserve_aspect() {
        let native = RecordingOptions::default();
        assert_eq!(constrained_size(3840, 2160, native), (3840, 2160));
        let options = RecordingOptions { max_width: Some(1920), max_height: Some(1080), ..native };
        assert_eq!(constrained_size(3840, 2160, options), (1920, 1080));
        assert_eq!(
            editor_ready_fps_filter(options.fps),
            "fps=fps=30:round=near:start_time=0"
        );
    }

    #[test]
    fn gpu_progress_anchors_start_to_encoded_media_time() {
        let mut frame = 0;
        let mut out_time_us = 0;
        assert_eq!(
            parse_gpu_progress_line("frame=37", &mut frame, &mut out_time_us),
            None
        );
        assert_eq!(
            parse_gpu_progress_line("out_time_us=616667", &mut frame, &mut out_time_us),
            None
        );
        let lead = parse_gpu_progress_line("progress=continue", &mut frame, &mut out_time_us)
            .expect("complete progress block");
        assert_eq!(lead, Duration::from_micros(616_667));
    }

    #[test]
    fn capture_segment_validation_rejects_header_only_files() {
        let path = std::env::temp_dir().join(format!(
            "snap-empty-segment-test-{}-{}.mp4",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, [0u8; 128]).unwrap();
        let error = validate_capture_segment(&path).unwrap_err();
        assert!(error.contains("empty or header-only"));
        std::fs::remove_file(path).unwrap();
    }
}
