use crate::proxy::{run_proxy, ActiveSessionContext};
use crate::remux::{
    probe_media, remux_hls_url_to_mp4, remux_to_mp4, remux_ts_segments_to_mp4, ProbeSummary,
};
use crate::sniffer::{fetch_complete_stream, is_encrypted_hls_playlist};
use crate::storage::{MediaStore, MediaStreamRecord, SearchFilter};
use crate::url_parser::{parse_video_url, SiteKind};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::oneshot;
use tracing::info;

#[derive(Debug, Clone)]
pub struct CaptureOptions {
    pub url: String,
    pub data_dir: PathBuf,
    pub proxy_addr: Option<SocketAddr>,
    pub chrome_bin: Option<PathBuf>,
    pub timeout_secs: u64,
    pub min_media_bytes: u64,
    pub output: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureResult {
    pub site: SiteKind,
    pub modal_id: Option<String>,
    pub search_keyword: Option<String>,
    pub video_stream_id: String,
    pub audio_stream_id: Option<String>,
    pub output_mp4: String,
    pub probe: ProbeSummary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrackKind {
    VideoOnly,
    AudioOnly,
    Muxed,
    Unknown,
}

/// Detect a local Chromium/Chrome executable across macOS, Linux, and Windows.
pub fn detect_chrome_binary(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        if p.exists() {
            return Ok(p.to_path_buf());
        }
        bail!("specified chrome binary does not exist: {}", p.display());
    }

    let candidates = [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
    ];

    for c in candidates {
        let p = PathBuf::from(c);
        if p.exists() {
            return Ok(p);
        }
    }

    bail!("could not locate Chrome/Chromium; pass --chrome-bin <path>")
}

fn is_ignored_asset(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains("uuu_265.mp4")
        || lower.contains("douyinstatic.com")
        || lower.contains("byteeffecttos.com")
        || lower.contains("hdslb.com/bfs/static")
        || lower.contains("bilivideo.com/bfs/")
}

fn is_hls_record(rec: &MediaStreamRecord) -> bool {
    let ct = rec.content_type.to_ascii_lowercase();
    ct.contains("mpegurl") || rec.url.to_ascii_lowercase().contains(".m3u8")
}

fn is_ts_segment(rec: &MediaStreamRecord) -> bool {
    let ct = rec.content_type.to_ascii_lowercase();
    ct.contains("mp2t") || rec.raw_path.to_ascii_lowercase().ends_with(".ts")
}

async fn classify_track(raw_path: &Path) -> TrackKind {
    let Ok(output) = Command::new("ffprobe")
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_streams",
        ])
        .arg(raw_path)
        .output()
        .await
    else {
        return TrackKind::Unknown;
    };

    if !output.status.success() {
        return TrackKind::Unknown;
    }

    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else {
        return TrackKind::Unknown;
    };

    let mut has_video = false;
    let mut has_audio = false;
    if let Some(streams) = v["streams"].as_array() {
        for s in streams {
            // Skip DRM / Common Encryption streams (encv / enca / cenc)
            if let Some(tag) = s["codec_tag_string"].as_str() {
                if tag == "encv" || tag == "enca" {
                    return TrackKind::Unknown;
                }
            }
            match s["codec_type"].as_str() {
                Some("video") => has_video = true,
                Some("audio") => has_audio = true,
                _ => {}
            }
        }
    }

    match (has_video, has_audio) {
        (true, true) => TrackKind::Muxed,
        (true, false) => TrackKind::VideoOnly,
        (false, true) => TrackKind::AudioOnly,
        (false, false) => TrackKind::Unknown,
    }
}

fn sanitize_filename(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || !c.is_ascii() {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// End-to-end automated capture workflow:
/// 1. Parse target Douyin URL
/// 2. Start local HTTPS MITM proxy on an ephemeral or configured port
/// 3. Launch isolated Chrome routed through the local proxy to the canonical video URL
/// 4. Sniff & classify DASH video/audio tracks (or muxed MP4) via ffprobe
/// 5. Stream-fetch remaining bytes for complete tracks
/// 6. Losslessly remux into a verified faststart MP4
pub async fn run_automated_capture(opts: CaptureOptions) -> Result<CaptureResult> {
    let parsed = parse_video_url(&opts.url)?;
    let target_open_url = parsed
        .canonical_video_url
        .clone()
        .unwrap_or_else(|| parsed.raw_url.clone());

    let chrome_bin = detect_chrome_binary(opts.chrome_bin.as_deref())?;

    let proxy_addr = match opts.proxy_addr {
        Some(a) => a,
        None => {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            drop(listener);
            addr
        }
    };

    let ca_dir = opts.data_dir.join("ca");
    let raw_dir = opts.data_dir.join("raw");
    let exports_dir = opts.data_dir.join("exports");
    let db_path = opts.data_dir.join("index.db");
    let store = MediaStore::open(&db_path)?;

    let existing_ids: HashSet<String> = store
        .list_streams(500)?
        .into_iter()
        .map(|r| r.stream_id)
        .collect();

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let store_for_proxy = store.clone();
    let ca_dir_clone = ca_dir.clone();
    let raw_dir_clone = raw_dir.clone();
    let initial_ctx = ActiveSessionContext {
        modal_id: parsed.modal_id.clone(),
        search_keyword: parsed.search_keyword.clone(),
        lock_context: parsed.modal_id.is_some(),
    };

    let proxy_task = tokio::spawn(async move {
        let _ = run_proxy(
            proxy_addr,
            &ca_dir_clone,
            store_for_proxy,
            raw_dir_clone,
            initial_ctx,
            async {
                let _ = shutdown_rx.await;
            },
        )
        .await;
    });

    tokio::time::sleep(Duration::from_millis(250)).await;

    let profile_dir = std::env::temp_dir().join(format!(
        "douyin-sniffer-chrome-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&profile_dir);
    std::fs::create_dir_all(&profile_dir)?;

    info!(
        proxy = %proxy_addr,
        url = %target_open_url,
        "launching isolated Chrome for automated media capture"
    );

    let mut chrome_child = Command::new(&chrome_bin)
        .arg(format!("--proxy-server=http://{proxy_addr}"))
        .arg("--ignore-certificate-errors")
        .arg(format!("--user-data-dir={}", profile_dir.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg(&target_open_url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .with_context(|| format!("failed launching Chrome at {}", chrome_bin.display()))?;

    let deadline = Instant::now() + Duration::from_secs(opts.timeout_secs);
    let mut selected_video: Option<MediaStreamRecord> = None;
    let mut selected_audio: Option<MediaStreamRecord> = None;
    let mut selected_hls: Option<MediaStreamRecord> = None;
    let mut is_muxed = false;

    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_secs(1)).await;

        let records = store.search(&SearchFilter {
            modal_id: parsed.modal_id.clone(),
            limit: 50,
            ..Default::default()
        })?;

        for rec in records {
            if is_ignored_asset(&rec.url) {
                continue;
            }
            if is_hls_record(&rec) {
                if let Ok(text) = std::fs::read_to_string(&rec.raw_path) {
                    if !is_encrypted_hls_playlist(&text) && text.contains("#EXTINF") {
                        selected_hls = Some(rec);
                        break;
                    }
                }
                continue;
            }
            // Individual HLS .ts chunks should not be treated as a full standalone video.
            if is_ts_segment(&rec) {
                continue;
            }
            let effective_size = rec.total_size.unwrap_or(rec.received_bytes);
            if effective_size < opts.min_media_bytes {
                continue;
            }
            let _is_new = !existing_ids.contains(&rec.stream_id);
            let kind = classify_track(Path::new(&rec.raw_path)).await;
            match kind {
                TrackKind::Muxed => {
                    selected_video = Some(rec);
                    is_muxed = true;
                    break;
                }
                TrackKind::VideoOnly => {
                    let replace = selected_video
                        .as_ref()
                        .map(|cur| {
                            effective_size > cur.total_size.unwrap_or(cur.received_bytes)
                        })
                        .unwrap_or(true);
                    if replace {
                        selected_video = Some(rec);
                    }
                }
                TrackKind::AudioOnly => {
                    let replace = selected_audio
                        .as_ref()
                        .map(|cur| {
                            effective_size > cur.total_size.unwrap_or(cur.received_bytes)
                        })
                        .unwrap_or(true);
                    if replace {
                        selected_audio = Some(rec);
                    }
                }
                TrackKind::Unknown => {}
            }
        }

        if selected_hls.is_some() || is_muxed || (selected_video.is_some() && selected_audio.is_some()) {
            break;
        }
    }

    let _ = chrome_child.kill().await;
    let _ = shutdown_tx.send(());
    let _ = proxy_task.await;
    let _ = std::fs::remove_dir_all(&profile_dir);

    if let Some(hls_rec) = selected_hls {
        let out_path = opts.output.unwrap_or_else(|| {
            let id_part = parsed
                .modal_id
                .as_deref()
                .unwrap_or(&hls_rec.stream_id[..8]);
            exports_dir.join(format!("{id_part}.mp4"))
        });
        let probe = remux_hls_url_to_mp4(
            &hls_rec.url,
            Some(Path::new(&hls_rec.raw_path)),
            &parsed.referer,
            &out_path,
        )
        .await?;
        store.set_exported_mp4(&hls_rec.stream_id, &out_path.to_string_lossy())?;
        return Ok(CaptureResult {
            site: parsed.site,
            modal_id: parsed.modal_id,
            search_keyword: parsed.search_keyword,
            video_stream_id: hls_rec.stream_id,
            audio_stream_id: None,
            output_mp4: out_path.to_string_lossy().to_string(),
            probe,
        });
    }

    // Fallback for players (e.g. Tencent Video) that stream indexed MPEG-TS chunks directly without a separate .m3u8 request.
    if selected_video.is_none() {
        let all_for_modal = store.search(&SearchFilter {
            modal_id: parsed.modal_id.clone(),
            complete_only: true,
            limit: 500,
            ..Default::default()
        })?;

        let mut indexed_ts: BTreeMap<u64, MediaStreamRecord> = BTreeMap::new();
        let mut fallback_idx: u64 = 10_000;
        for rec in all_for_modal {
            if is_ts_segment(&rec) && rec.received_bytes > 10_000 {
                let idx = url::Url::parse(&rec.url)
                    .ok()
                    .and_then(|u| {
                        u.query_pairs()
                            .find(|(k, _)| k == "index")
                            .and_then(|(_, v)| v.parse::<u64>().ok())
                    })
                    .unwrap_or_else(|| {
                        fallback_idx += 1;
                        fallback_idx
                    });
                indexed_ts.entry(idx).or_insert(rec);
            }
        }

        if !indexed_ts.is_empty() {
            let ordered: Vec<MediaStreamRecord> = indexed_ts.into_values().collect();
            let first_id = ordered[0].stream_id.clone();
            let path_bufs: Vec<PathBuf> = ordered
                .iter()
                .map(|r| PathBuf::from(&r.raw_path))
                .collect();
            let path_refs: Vec<&Path> = path_bufs.iter().map(|p| p.as_path()).collect();

            let out_path = opts.output.unwrap_or_else(|| {
                let id_part = parsed.modal_id.as_deref().unwrap_or(&first_id[..8]);
                exports_dir.join(format!("{id_part}.mp4"))
            });

            info!(
                segments = path_refs.len(),
                "concatenating captured MPEG-TS segments into MP4"
            );
            let probe = remux_ts_segments_to_mp4(&path_refs, &out_path).await?;
            store.set_exported_mp4(&first_id, &out_path.to_string_lossy())?;
            return Ok(CaptureResult {
                site: parsed.site,
                modal_id: parsed.modal_id,
                search_keyword: parsed.search_keyword,
                video_stream_id: first_id,
                audio_stream_id: None,
                output_mp4: out_path.to_string_lossy().to_string(),
                probe,
            });
        }
    }

    let video_rec = selected_video.context(
        "timed out waiting for unencrypted video stream; if the page requires login, verification, or uses DRM, DRM-protected content is not supported",
    )?;

    info!(
        video_id = %video_rec.stream_id,
        audio_id = ?selected_audio.as_ref().map(|a| &a.stream_id),
        "fetching complete media tracks"
    );

    let complete_video = if video_rec.is_complete {
        video_rec
    } else {
        fetch_complete_stream(&store, &video_rec.stream_id).await?
    };

    let complete_audio = match selected_audio {
        Some(a) if !is_muxed => {
            if a.is_complete {
                Some(a)
            } else {
                Some(fetch_complete_stream(&store, &a.stream_id).await?)
            }
        }
        _ => None,
    };

    let out_path = opts.output.unwrap_or_else(|| {
        let id_part = parsed
            .modal_id
            .as_deref()
            .unwrap_or(&complete_video.stream_id[..8]);
        let label = parsed
            .search_keyword
            .as_deref()
            .map(sanitize_filename)
            .filter(|s| !s.is_empty());
        match label {
            Some(l) => exports_dir.join(format!("{id_part}-{l}.mp4")),
            None => exports_dir.join(format!("{id_part}.mp4")),
        }
    });

    let audio_path_buf = complete_audio.as_ref().map(|a| PathBuf::from(&a.raw_path));
    let probe = remux_to_mp4(
        Path::new(&complete_video.raw_path),
        audio_path_buf.as_deref(),
        &out_path,
    )
    .await?;

    // Double check output with ffprobe
    let _ = probe_media(&out_path).await?;
    store.set_exported_mp4(&complete_video.stream_id, &out_path.to_string_lossy())?;

    Ok(CaptureResult {
        site: parsed.site,
        modal_id: parsed.modal_id,
        search_keyword: parsed.search_keyword,
        video_stream_id: complete_video.stream_id,
        audio_stream_id: complete_audio.map(|a| a.stream_id),
        output_mp4: out_path.to_string_lossy().to_string(),
        probe,
    })
}
