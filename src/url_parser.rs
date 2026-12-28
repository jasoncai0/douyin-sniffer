use anyhow::{Context, Result};
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use url::Url;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ParsedDouyinUrl {
    pub raw_url: String,
    pub host: String,
    pub search_keyword: Option<String>,
    pub modal_id: Option<String>,
    pub aid: Option<String>,
    pub search_type: Option<String>,
    pub canonical_video_url: Option<String>,
}

/// Parse a Douyin search or video URL and extract keyword, modal_id/aweme_id, and canonical link.
pub fn parse_douyin_url(input: &str) -> Result<ParsedDouyinUrl> {
    let parsed = Url::parse(input.trim()).with_context(|| format!("invalid URL: {input}"))?;
    let host = parsed.host_str().unwrap_or_default().to_string();

    let mut search_keyword = None;
    let mut modal_id = None;
    let mut aid = None;
    let mut search_type = None;

    let segments: Vec<&str> = parsed
        .path_segments()
        .map(|s| s.filter(|seg| !seg.is_empty()).collect())
        .unwrap_or_default();

    if segments.len() >= 2 && segments[0] == "search" {
        let decoded = percent_decode_str(segments[1]).decode_utf8_lossy().to_string();
        if !decoded.is_empty() {
            search_keyword = Some(decoded);
        }
    } else if segments.len() >= 2 && (segments[0] == "video" || segments[0] == "note") {
        let id = segments[1].trim();
        if id.chars().all(|c| c.is_ascii_digit()) && !id.is_empty() {
            modal_id = Some(id.to_string());
        }
    }

    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "modal_id" | "aweme_id" | "item_ids" if !v.is_empty() => {
                modal_id = Some(v.into_owned());
            }
            "aid" if !v.is_empty() => {
                aid = Some(v.into_owned());
            }
            "type" if !v.is_empty() => {
                search_type = Some(v.into_owned());
            }
            "keyword" if search_keyword.is_none() && !v.is_empty() => {
                search_keyword = Some(v.into_owned());
            }
            _ => {}
        }
    }

    let canonical_video_url = modal_id
        .as_ref()
        .map(|id| format!("https://www.douyin.com/video/{id}"));

    Ok(ParsedDouyinUrl {
        raw_url: input.trim().to_string(),
        host,
        search_keyword,
        modal_id,
        aid,
        search_type,
        canonical_video_url,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_douyin_search_modal_url() {
        let url = "https://www.douyin.com/search/AAA%E5%AE%87%E5%AE%99%E8%BE%B9%E8%A7%92%E6%96%99?aid=649a2b98-97cb-496c-82dc-a55f94f80a81&modal_id=7723612505989336370&type=general";
        let info = parse_douyin_url(url).unwrap();
        assert_eq!(info.host, "www.douyin.com");
        assert_eq!(info.search_keyword.as_deref(), Some("AAA宇宙边角料"));
        assert_eq!(info.modal_id.as_deref(), Some("7723612505989336370"));
        assert_eq!(
            info.aid.as_deref(),
            Some("649a2b98-97cb-496c-82dc-a55f94f80a81")
        );
        assert_eq!(info.search_type.as_deref(), Some("general"));
        assert_eq!(
            info.canonical_video_url.as_deref(),
            Some("https://www.douyin.com/video/7723612505989336370")
        );
    }

    #[test]
    fn parses_direct_video_url() {
        let url = "https://www.douyin.com/video/7723612505989336370";
        let info = parse_douyin_url(url).unwrap();
        assert_eq!(info.modal_id.as_deref(), Some("7723612505989336370"));
        assert_eq!(info.search_keyword, None);
    }
}
