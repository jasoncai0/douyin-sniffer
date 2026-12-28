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
