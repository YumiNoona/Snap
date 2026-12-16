//! Snap owns a known capture engine instead of relying on an arbitrary PATH
//! FFmpeg. Release 8.1 lacks WGC's idle-frame fix (FFmpeg 9627f97678).
use std::{io::{Read, Write}, path::PathBuf, sync::Mutex, time::Duration};
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Deserialize)]
struct Engine { version: String, url: String, sha256: String }
fn engine() -> Engine {
    serde_json::from_str(include_str!("../resources/media-engine.json")).expect("Invalid media engine manifest")
}
fn directory() -> Result<PathBuf, String> {
    Ok(PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or("FFmpeg tools folder is unavailable")?)
        .join("Snap").join("tools").join(engine().version))
}

pub(crate) fn installed(name: &str) -> Option<PathBuf> {
    let file = format!("{name}.exe");
    let bundled = std::env::current_exe().ok()?.parent()?.join("media-tools").join(&file);
    if bundled.is_file() { return Some(bundled); }
    let directory = directory().ok()?;
    let path = directory.join(file);
    // Only use an installation after both tools have been verified and installed.
    (directory.join("ready").is_file() && path.is_file()).then_some(path)
}

pub(crate) fn install() -> Result<String, String> {
    static INSTALL: Mutex<()> = Mutex::new(());
    let _guard = INSTALL.lock().map_err(|_| "FFmpeg installer is unavailable")?;
    if crate::capture::recording_is_active() { return Err("Finish the current recording before updating FFmpeg".into()); }
    if installed("ffmpeg").is_some() && installed("ffprobe").is_some() {
        return Ok("The recording engine is ready.".into());
    }
    let engine = engine();
    let directory = directory()?;
    std::fs::create_dir_all(&directory).map_err(|e| format!("Cannot create FFmpeg tools folder: {e}"))?;
    let archive_path = directory.join("engine.download");
    let result = (|| {
        let client = reqwest::blocking::Client::builder().connect_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(900)).user_agent("Snap-media-engine").build().map_err(|e| e.to_string())?;
        let mut response = client.get(&engine.url).send().and_then(|r| r.error_for_status())
            .map_err(|e| format!("FFmpeg download could not start. Check your connection: {e}"))?;
        let mut archive = std::fs::File::create(&archive_path).map_err(|e| e.to_string())?;
        let mut hash = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        let mut received = 0u64;
        loop {
            let count = response.read(&mut buffer).map_err(|e| format!("FFmpeg download interrupted: {e}"))?;
            if count == 0 { break; }
            received += count as u64;
            if received > 300 * 1024 * 1024 { return Err("FFmpeg download exceeded its size limit".into()); }
            archive.write_all(&buffer[..count]).map_err(|e| e.to_string())?;
            hash.update(&buffer[..count]);
        }
        if format!("{:x}", hash.finalize()) != engine.sha256 { return Err("FFmpeg download checksum did not match".into()); }
        drop(archive);
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&archive_path).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        for name in ["ffmpeg.exe", "ffprobe.exe", "LICENSE"] {
            let index = (0..zip.len()).find(|&index| zip.by_index(index).is_ok_and(|entry| entry.name().ends_with(&format!("/bin/{name}")) || (name == "LICENSE" && entry.name().ends_with("/LICENSE"))))
                .ok_or_else(|| format!("FFmpeg archive is missing {name}"))?;
            let mut entry = zip.by_index(index).map_err(|e| e.to_string())?;
            if entry.size() > 200 * 1024 * 1024 { return Err("FFmpeg archive entry exceeded its size limit".into()); }
            let temporary = directory.join(format!("{name}.partial"));
            let mut output = std::fs::File::create(&temporary).map_err(|e| e.to_string())?;
            std::io::copy(&mut entry, &mut output).map_err(|e| e.to_string())?;
            output.sync_all().map_err(|e| e.to_string())?;
            drop(output);
            std::fs::rename(temporary, directory.join(name)).map_err(|e| e.to_string())?;
        }
        // Publish last: a failed/interrupted extraction is never selected.
        std::fs::write(directory.join("ready"), &engine.version).map_err(|e| e.to_string())?;
        Ok("The recording engine is ready.".to_string())
    })();
    let _ = std::fs::remove_file(archive_path);
    result
}

#[cfg(test)]
mod tests {
    #[test]
    #[ignore = "Downloads and verifies the pinned Windows recording engine"]
    fn install_pinned_engine() {
        super::install().unwrap();
        assert!(super::installed("ffmpeg").unwrap().is_file());
        let output = crate::process::background_command("ffmpeg").args(["-hide_banner", "-h", "filter=gfxcapture"]).output().unwrap();
        assert!(String::from_utf8_lossy(&output.stdout).contains("dup_frames"));
    }
}
