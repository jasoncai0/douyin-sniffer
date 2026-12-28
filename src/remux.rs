use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;
use tokio::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeSummary {
    pub format_name: String,
    pub duration_secs: Option<f64>,
    pub size_bytes: Option<u64>,
    pub codecs: Vec<String>,
}

/// Losslessly remux one stream (or separate video + audio tracks) into a standard faststart MP4.
pub async fn remux_to_mp4(
    video_input: &Path,
    audio_input: Option<&Path>,
    output_mp4: &Path,
) -> Result<ProbeSummary> {
    if !video_input.exists() {
        bail!("video input does not exist: {}", video_input.display());
    }
    if let Some(parent) = output_mp4.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let mut cmd = Command::new("ffmpeg");
    cmd.arg("-y")
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-i")
        .arg(video_input);

    if let Some(audio) = audio_input {
        if !audio.exists() {
            bail!("audio input does not exist: {}", audio.display());
        }
        cmd.arg("-i").arg(audio);
    }

    cmd.arg("-c")
        .arg("copy")
        .arg("-movflags")
        .arg("+faststart")
        .arg(output_mp4);

    let output = cmd
        .output()
        .await
        .context("failed to execute ffmpeg; ensure ffmpeg is installed in PATH")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("ffmpeg remux failed: {stderr}");
    }

    probe_media(output_mp4).await
}

/// Losslessly remux an unencrypted HLS (.m3u8) URL into a standard faststart MP4.
/// Refuses encrypted/DRM-protected playlists containing `#EXT-X-KEY`.
pub async fn remux_hls_url_to_mp4(
    m3u8_url: &str,
    captured_playlist_path: Option<&Path>,
    referer: &str,
    output_mp4: &Path,
) -> Result<ProbeSummary> {
    if let Some(p) = captured_playlist_path {
        if let Ok(text) = std::fs::read_to_string(p) {
            if crate::sniffer::is_encrypted_hls_playlist(&text) {
                bail!("refusing encrypted/DRM HLS playlist (#EXT-X-KEY detected); only unencrypted streams are supported");
            }
        }
    }

    if let Some(parent) = output_mp4.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let mut cmd = Command::new("ffmpeg");
    cmd.arg("-y")
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("error");

    if !referer.is_empty() {
        cmd.arg("-headers").arg(format!("Referer: {referer}\r\n"));
    }

    cmd.arg("-i")
        .arg(m3u8_url)
        .arg("-c")
        .arg("copy")
        .arg("-bsf:a")
        .arg("aac_adtstoasc")
        .arg("-movflags")
        .arg("+faststart")
        .arg(output_mp4);

    let output = cmd
        .output()
        .await
        .context("failed to execute ffmpeg for HLS remux")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("ffmpeg HLS remux failed: {stderr}");
    }

    probe_media(output_mp4).await
}

/// Losslessly concatenate ordered MPEG-TS segments into a single faststart MP4.
pub async fn remux_ts_segments_to_mp4(
    segment_paths: &[&Path],
    output_mp4: &Path,
) -> Result<ProbeSummary> {
    if segment_paths.is_empty() {
        bail!("no TS segments provided for concatenation");
    }
    if let Some(parent) = output_mp4.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let list_path = std::env::temp_dir().join(format!(
        "douyin-sniffer-concat-{}.txt",
        std::process::id()
    ));
    let mut list_content = String::new();
    for p in segment_paths {
        let abs = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let escaped = abs.to_string_lossy().replace('\'', "'\\''");
        list_content.push_str(&format!("file '{escaped}'\n"));
    }
    std::fs::write(&list_path, list_content)?;

    let output = Command::new("ffmpeg")
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
        ])
        .arg(&list_path)
        .args([
            "-c",
            "copy",
            "-bsf:a",
            "aac_adtstoasc",
            "-movflags",
            "+faststart",
        ])
        .arg(output_mp4)
        .output()
        .await
        .context("failed to execute ffmpeg concat for TS segments")?;

    let _ = std::fs::remove_file(&list_path);

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("ffmpeg TS concat failed: {stderr}");
    }

    probe_media(output_mp4).await
}

/// Inspect exported MP4 metadata via `ffprobe`.
pub async fn probe_media(path: &Path) -> Result<ProbeSummary> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .output()
        .await
        .context("failed to execute ffprobe")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("ffprobe failed: {stderr}");
    }

    let v: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let format_name = v["format"]["format_name"]
        .as_str()
        .unwrap_or("unknown")
        .to_string();
    let duration_secs = v["format"]["duration"]
        .as_str()
        .and_then(|s| s.parse::<f64>().ok());
    let size_bytes = v["format"]["size"]
        .as_str()
        .and_then(|s| s.parse::<u64>().ok());

    let codecs = v["streams"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|s| s["codec_name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    Ok(ProbeSummary {
        format_name,
        duration_secs,
        size_bytes,
        codecs,
    })
}
