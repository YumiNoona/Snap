# Snap 9.8.3

- Fix static window/region capture stalling and producing header-only MP4s. Snap now uses a checksum-pinned engine with FFmpeg's WGC idle-frame fix, verifies that capability, and enables repeated frames explicitly.
- The installer includes the engine. Portable EXEs install the same verified engine once per user when necessary, without relying on WinGet or replacing system FFmpeg.
- Starting is acknowledged immediately, slow camera/audio scans no longer hold back screen targets, and native enumeration/recovery no longer block the window event loop. Duplicate capture-mode clicks cannot start competing operations.
- Automatic uses 30 FPS and conservative resolution/bitrate limits. Manual 60 FPS/native quality remains available. Encoder selection prefers the display adapter's vendor and verifies real output before reporting Recording.
- Drivers that reject D3D11 scaling textures use a bounded native resize with hardware encoding. The explicitly enabled CPU encoder works in Automatic mode too.
- Write small recoverable fragments throughout capture, preserve the fast stream-copy save path, and show specific engine/empty-video/finalization errors. Startup checks reserve space for a short recording, with a continuing low-space guard, instead of demanding an hour's free storage for every click.
- Custom selection shows the actual desktop; finalization restores the minimized launcher; closing the editor returns to the recorder. Disable microphone-meter polling during recording.
- Missing or failed optional camera/audio devices show a track warning and preserve the screen recording. Microphone capture defaults off on a new installation. Audio muxing pads short/silent tracks so they cannot truncate video.

## Validation

Live Windows tests cover display, region and window capture; static content;
pause/resume; readable constant-frame-rate saved videos; GPU-resize failure and
fallback; NVENC; Media Foundation hardware; and explicitly enabled x264.
The real Full Screen launcher workflow saved a 76-second H.264/AAC recording
and opened it in the editor. Automated launcher coverage includes pending
camera/audio discovery, immediate preparation feedback, duplicate clicks and
the compatibility setting surviving a cached Automatic profile.

The Windows Normal Select cursor snapshot is classified as a live desktop test,
alongside the capture smoke tests: remote/automation desktops can expose an
empty cursor. Deterministic cursor pixel/alpha tests remain in the normal suite.

Test hardware: Intel i7-8700, RTX 4060 Ti, 1920×1080 desktop. A 15-second mostly
static desktop recording sample (including Snap's child processes and WebView2,
development build) used 0.039 CPU cores / 0.32% of 12 logical processors and
519 MB private memory. This is not a game-load benchmark. Other GPUs, laptop
power modes, multiple displays, HDR, protected applications and exclusive
fullscreen games require separate hardware validation; these tests do not
establish universal compatibility.

The downloads are `Snap_9.8.3_x64-setup.exe` (installs recorder and editor),
`Snap_9.8.3_x64.exe` (standalone recorder and editor), and
`Snap_Editor_9.8.3_x64.exe` (standalone editing only).
`latest.json` remains for existing in-app updates; signatures are embedded in
that manifest and checksums remain in build records. GitHub adds source archives
automatically. The installer contains the
engine binaries and GPL license; engine provenance and SHA-256 are recorded in
`src-tauri/resources/media-engine.json`.
