use crate::storage::{MediaStore, MediaStreamRecord};
use crate::url_parser::referer_for_stream_url;
use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::fs::OpenOptions;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use url::Url;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentRange {
    pub start: u64,
    pub end_inclusive: u64,
    pub total: Option<u64>,
}

/// Parse HTTP `Content-Range: bytes <start>-<end>/<total|*>`.
pub fn parse_content_range(header: &str) -> Option<ContentRange> {
    let rest = header.trim().strip_prefix("bytes ")?.trim();
    let (range_part, total_part) = rest.split_once('/')?;
    let (start_s, end_s) = range_part.split_once('-')?;
    let start: u64 = start_s.trim().parse().ok()?;
    let end_inclusive: u64 = end_s.trim().parse().ok()?;
    if end_inclusive < start {
        return None;
    }
    let total = if total_part.trim() == "*" {
        None
    } else {
        total_part.trim().parse::<u64>().ok()
    };
    Some(ContentRange {
        start,
        end_inclusive,
        total,
    })
}

/// Check if an HTTP response carries a video/audio/HLS stream worth capturing.
pub fn is_media_response(content_type: &str, url: &str) -> bool {
    let ct = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    let lower_url = url.to_ascii_lowercase();
    if lower_url.contains(".m3u8") {
        return true;
    }

    if lower_url.contains("googlevideo.com/videoplayback") {
        return true;
    }

    if ct.starts_with("video/")
        || ct == "audio/mp4"
        || ct == "audio/webm"
        || ct == "audio/mpeg"
        || ct == "application/vnd.apple.mpegurl"
        || ct == "application/x-mpegurl"
        || ct == "application/dash+xml"
    {
        return true;
    }

    if ct == "application/octet-stream" || ct.is_empty() {
        return lower_url.contains(".mp4")
            || lower_url.contains(".m4s")
            || lower_url.contains(".flv")
            || lower_url.contains(".m3u8")
            || lower_url.contains(".ts")
            || lower_url.contains("mime_type=video")
            || lower_url.contains("video_id=")
            || lower_url.contains("bilivideo.com")
            || lower_url.contains("bilivideo.cn")
            || lower_url.contains("/upgcxcode/")
            || lower_url.contains("xhscdn.com")
            || lower_url.contains("kwaicdn.com")
            || lower_url.contains("kwimgs.com")
            || lower_url.contains("yximgs.com");
    }

    false
}

/// Build a deterministic stream ID by stripping volatile CDN signing query params when safe,
/// while preserving `video_id` / `item_id` / path identity.
pub fn compute_stream_id(raw_url: &str) -> String {
    let normalized = match Url::parse(raw_url) {
        Ok(u) => {
            let host = u.host_str().unwrap_or_default();
            let path = u.path();
            // 1. Douyin / Huoshan TOS VOD: strip rotating CDN edge host & signature prefix /<sig>/<ts>/video/tos/...
            if let Some(idx) = path.find("/video/tos/") {
                let canonical_path = &path[idx..];
                let video_id = u
                    .query_pairs()
                    .find(|(k, _)| k == "video_id" || k == "item_id" || k == "aweme_id")
                    .map(|(k, v)| format!("{k}={v}"));
                match video_id {
                    Some(vid) => format!("{canonical_path}?{vid}"),
                    None => canonical_path.to_string(),
                }
            } else if (host.contains("bilivideo.com")
                || host.contains("bilivideo.cn")
                || path.contains("/upgcxcode/"))
                && path.contains(".m4s")
            {
                // 2. Bilibili DASH .m4s: strip rotating mirror/MCDN hostname
                let filename = path.rsplit('/').next().unwrap_or(path);
                format!("bilibili/{filename}")
            } else if host.contains("googlevideo.com") && path.contains("/videoplayback") {
                // 3. YouTube DASH videoplayback: strip rotating rrN---sn-* host and volatile range= param
                let id = u
                    .query_pairs()
                    .find(|(k, _)| k == "id" || k == "ei")
                    .map(|(_, v)| v.into_owned())
                    .unwrap_or_default();
                let itag = u
                    .query_pairs()
                    .find(|(k, _)| k == "itag")
                    .map(|(_, v)| v.into_owned())
                    .unwrap_or_default();
                format!("youtube/{id}/itag={itag}")
            } else if (host.contains("xhscdn.com")
                || host.contains("kwaicdn.com")
                || host.contains("kwimgs.com")
                || host.contains("yximgs.com"))
                && path.ends_with(".mp4")
            {
                // 4. Xiaohongshu / Kuaishou CDN: strip edge host differences
                let filename = path.rsplit('/').next().unwrap_or(path);
                format!("cdn-mp4/{filename}")
            } else {
                let video_id = u
                    .query_pairs()
                    .find(|(k, _)| {
                        k == "video_id" || k == "item_id" || k == "aweme_id" || k == "vid"
                    })
                    .map(|(k, v)| format!("{k}={v}"));
                match video_id {
                    Some(vid) => format!("{host}{path}?{vid}"),
                    None => format!("{host}{path}"),
                }
            }
        }
        Err(_) => raw_url.to_string(),
    };

    let mut hasher = Sha256::new();
    hasher.update(normalized.as_bytes());
    let digest = hasher.finalize();
    hex::encode(&digest[..12])
}

/// Check whether an HLS (.m3u8) playlist declares encryption / DRM (`#EXT-X-KEY`).
pub fn is_encrypted_hls_playlist(content: &str) -> bool {
    content.lines().any(|line| {
        let t = line.trim();
        t.starts_with("#EXT-X-KEY:") && !t.contains("METHOD=NONE")
    })
}

pub fn extension_for_content_type(content_type: &str, url: &str) -> &'static str {
    let ct = content_type.to_ascii_lowercase();
    if ct.contains("mpegurl") || url.contains(".m3u8") {
        "m3u8"
    } else if ct.contains("flv") || url.contains(".flv") {
        "flv"
    } else if ct.contains("mp2t") || url.contains(".ts") {
        "ts"
    } else if ct.contains("webm") {
        "webm"
    } else if ct.contains("audio/mp4") {
        "m4a"
    } else {
        "mp4"
    }
}

/// Parse YouTube-style `?range=start-end` query param when `Content-Range` header is absent.
pub fn parse_url_query_range(raw_url: &str) -> Option<(u64, u64, Option<u64>)> {
    let u = Url::parse(raw_url).ok()?;
    let range_val = u.query_pairs().find(|(k, _)| k == "range")?.1;
    let (a, b) = range_val.split_once('-')?;
    let start: u64 = a.parse().ok()?;
    let end: u64 = b.parse().ok()?;
    if end < start {
        return None;
    }
    let total = u
        .query_pairs()
        .find(|(k, _)| k == "clen")
        .and_then(|(_, v)| v.parse::<u64>().ok());
    Some((start, end, total))
}

/// Write a captured HTTP response payload (200 full or 206 partial) at the exact byte offset
/// and update range coverage in SQLite.
pub fn record_media_payload(
    store: &MediaStore,
    raw_dir: &Path,
    url: &str,
    content_type: &str,
    content_range_header: Option<&str>,
    body: &[u8],
    modal_id_hint: Option<&str>,
    search_keyword_hint: Option<&str>,
) -> Result<MediaStreamRecord> {
    std::fs::create_dir_all(raw_dir)?;

    let stream_id = compute_stream_id(url);
    let ext = extension_for_content_type(content_type, url);
    let raw_path: PathBuf = raw_dir.join(format!("{stream_id}.{ext}"));

    let (range_start, range_end, total_size) = if let Some(cr) = content_range_header
        .and_then(parse_content_range)
    {
        (cr.start, cr.end_inclusive, cr.total)
    } else if let Some((s, e, t)) = parse_url_query_range(url) {
        (s, e, t)
    } else {
        let len = body.len() as u64;
        if len == 0 {
            (0, 0, Some(0))
        } else {
            (0, len - 1, Some(len))
        }
    };

    if !body.is_empty() {
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .read(true)
            .open(&raw_path)
            .with_context(|| format!("failed to open raw stream file {}", raw_path.display()))?;
        file.seek(SeekFrom::Start(range_start))?;
        file.write_all(body)?;
        file.flush()?;
    }

    let host = Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default();

    store.upsert_stream_segment(
        &stream_id,
        url,
        &host,
        content_type,
        &raw_path.to_string_lossy(),
        range_start,
        range_end,
        total_size,
        modal_id_hint,
        search_keyword_hint,
    )
}

/// Stream-download the full content of a previously captured (partial) stream URL directly to disk
/// and mark it complete in SQLite without buffering the file in memory.
pub async fn fetch_complete_stream(
    store: &MediaStore,
    stream_id: &str,
) -> Result<MediaStreamRecord> {
    use tokio::io::AsyncWriteExt;

    let rec = store
        .get_stream(stream_id)?
        .with_context(|| format!("stream_id not found: {stream_id}"))?;

    let client = reqwest::Client::builder()
        .user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
        .build()?;

    // For YouTube videoplayback URLs, strip volatile `range=` query param so full stream is fetched.
    let fetch_url = if rec.url.contains("googlevideo.com/videoplayback") {
        if let Ok(mut u) = Url::parse(&rec.url) {
            let pairs: Vec<(String, String)> = u
                .query_pairs()
                .filter(|(k, _)| k != "range")
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            u.query_pairs_mut().clear().extend_pairs(pairs);
            u.to_string()
        } else {
            rec.url.clone()
        }
    } else {
        rec.url.clone()
    };

    let referer = referer_for_stream_url(&fetch_url);
    let mut req_builder = client.get(&fetch_url);
    if !referer.is_empty() {
        req_builder = req_builder.header(http::header::REFERER, referer);
    }

    let mut resp = req_builder
        .send()
        .await
        .with_context(|| format!("failed requesting captured stream URL for {stream_id}"))?;

    if !resp.status().is_success() {
        bail!(
            "upstream returned HTTP {} when fetching stream {stream_id}",
            resp.status()
        );
    }

    let raw_path = PathBuf::from(&rec.raw_path);
    if let Some(parent) = raw_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let mut file = tokio::fs::File::create(&raw_path).await?;
    let mut written: u64 = 0;
    while let Some(chunk) = resp.chunk().await? {
        file.write_all(&chunk).await?;
        written += chunk.len() as u64;
    }
    file.flush().await?;

    let end_inclusive = if written == 0 { 0 } else { written - 1 };
    store.upsert_stream_segment(
        &rec.stream_id,
        &rec.url,
        &rec.host,
        &rec.content_type,
        &rec.raw_path,
        0,
        end_inclusive,
        Some(written),
        rec.modal_id.as_deref(),
        rec.search_keyword.as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_content_range_header() {
        let cr = parse_content_range("bytes 0-1048575/5242880").unwrap();
        assert_eq!(cr.start, 0);
        assert_eq!(cr.end_inclusive, 1_048_575);
        assert_eq!(cr.total, Some(5_242_880));
    }

    #[test]
    fn detects_media_content_types() {
        assert!(is_media_response("video/mp4; charset=binary", "https://a/b"));
        assert!(is_media_response("application/vnd.apple.mpegurl", "https://a/b"));
        assert!(is_media_response(
            "application/octet-stream",
            "https://upos-sz-mirrorcos.bilivideo.com/upgcxcode/12/34/1234-1-30080.m4s"
        ));
        assert!(!is_media_response("text/html", "https://www.douyin.com/search/test"));
    }

    #[test]
    fn normalizes_bilibili_cdn_m4s_across_mirror_hosts() {
        let a = compute_stream_id("https://upos-sz-mirrorcos.bilivideo.com/upgcxcode/12/34/123456-1-30080.m4s?e=111&uipk=5");
        let b = compute_stream_id("https://upos-sz-mirrorali.bilivideo.com/upgcxcode/12/34/123456-1-30080.m4s?e=222&uipk=5");
        let c = compute_stream_id("https://node1.edge.mountaintoys.cn:4483/upgcxcode/12/34/123456-1-30080.m4s?e=333");
        assert_eq!(a, b);
        assert_eq!(a, c);
    }

    #[test]
    fn normalizes_youtube_videoplayback_and_parses_query_range() {
        let u1 = "https://rr1---sn-abc.googlevideo.com/videoplayback?id=o-ABC123&itag=137&clen=5000000&range=0-1048575";
        let u2 = "https://rr3---sn-xyz.googlevideo.com/videoplayback?id=o-ABC123&itag=137&clen=5000000&range=1048576-2097151";
        assert_eq!(compute_stream_id(u1), compute_stream_id(u2));
        assert_eq!(parse_url_query_range(u1), Some((0, 1_048_575, Some(5_000_000))));
    }

    #[test]
    fn normalizes_xhs_and_kuaishou_cdn_mp4() {
        let x1 = compute_stream_id("https://sns-video-bd.xhscdn.com/stream/110/259/01e7abc.mp4?sign=1");
        let x2 = compute_stream_id("https://sns-video-hw.xhscdn.com/stream/110/259/01e7abc.mp4?sign=2");
        assert_eq!(x1, x2);

        let k1 = compute_stream_id("https://txmov2.a.kwimgs.com/upic/2026/12/demo.mp4?tag=1");
        let k2 = compute_stream_id("https://alimov2.a.yximgs.com/upic/2026/12/demo.mp4?tag=2");
        assert_eq!(k1, k2);
    }

    #[test]
    fn detects_encrypted_hls_playlists() {
        assert!(is_encrypted_hls_playlist(
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"https://example.com/k\"\nseg1.ts"
        ));
        assert!(!is_encrypted_hls_playlist(
            "#EXTM3U\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:4.0,\nseg1.ts"
        ));
        assert!(!is_encrypted_hls_playlist("#EXTM3U\n#EXTINF:4.0,\nseg1.ts"));
    }
}
