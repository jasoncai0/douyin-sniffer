use anyhow::{Context, Result};
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use url::Url;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SiteKind {
    Douyin,
    Bilibili,
    TencentVideo,
    Generic,
}

impl SiteKind {
    pub fn default_referer(self) -> &'static str {
        match self {
            SiteKind::Douyin => "https://www.douyin.com/",
            SiteKind::Bilibili => "https://www.bilibili.com/",
            SiteKind::TencentVideo => "https://v.qq.com/",
            SiteKind::Generic => "",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ParsedVideoUrl {
    pub site: SiteKind,
    pub raw_url: String,
    pub host: String,
    pub search_keyword: Option<String>,
    pub modal_id: Option<String>,
    pub aid: Option<String>,
    pub search_type: Option<String>,
    pub canonical_video_url: Option<String>,
    pub referer: String,
}

/// Backward-compatible alias for earlier callers.
pub type ParsedDouyinUrl = ParsedVideoUrl;

/// Detect site type from URL host.
pub fn detect_site(host: &str) -> SiteKind {
    let h = host.to_ascii_lowercase();
    if h.contains("douyin.com") || h.contains("douyinvod.com") || h.contains("iesdouyin.com") {
        SiteKind::Douyin
    } else if h.contains("bilibili.com")
        || h.contains("bilivideo.com")
        || h.contains("bilivideo.cn")
        || h.contains("b23.tv")
    {
        SiteKind::Bilibili
    } else if h.contains("v.qq.com")
        || h.contains("video.qq.com")
        || h.contains("qq.com")
    {
        SiteKind::TencentVideo
    } else {
        SiteKind::Generic
    }
}

/// Infer an appropriate HTTP Referer header for a captured CDN stream URL.
pub fn referer_for_stream_url(stream_url: &str) -> String {
    if let Ok(u) = Url::parse(stream_url) {
        let host = u.host_str().unwrap_or_default();
        let path = u.path();
        if path.contains("/upgcxcode/") {
            return SiteKind::Bilibili.default_referer().to_string();
        }
        let site = detect_site(host);
        if site != SiteKind::Generic {
            return site.default_referer().to_string();
        }
        return format!("{}://{}/", u.scheme(), host);
    }
    String::new()
}

/// Parse a video or search URL across Douyin, Bilibili, Tencent Video, and generic sites.
pub fn parse_video_url(input: &str) -> Result<ParsedVideoUrl> {
    let parsed = Url::parse(input.trim()).with_context(|| format!("invalid URL: {input}"))?;
    let host = parsed.host_str().unwrap_or_default().to_string();
    let site = detect_site(&host);

    let segments: Vec<&str> = parsed
        .path_segments()
        .map(|s| s.filter(|seg| !seg.is_empty()).collect())
        .unwrap_or_default();

    let mut search_keyword = None;
    let mut modal_id = None;
    let mut aid = None;
    let mut search_type = None;
    let mut canonical_video_url = None;

    match site {
        SiteKind::Douyin => {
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
                    "aid" if !v.is_empty() => aid = Some(v.into_owned()),
                    "type" if !v.is_empty() => search_type = Some(v.into_owned()),
                    "keyword" if search_keyword.is_none() && !v.is_empty() => {
                        search_keyword = Some(v.into_owned());
                    }
                    _ => {}
                }
            }

            canonical_video_url = modal_id
                .as_ref()
                .map(|id| format!("https://www.douyin.com/video/{id}"));
        }

        SiteKind::Bilibili => {
            // e.g. https://www.bilibili.com/video/BV1xx411c7mD/ or /bangumi/play/ep12345
            if segments.len() >= 2 && segments[0] == "video" {
                let id = segments[1].trim_end_matches('/');
                if !id.is_empty() {
                    modal_id = Some(id.to_string());
                    canonical_video_url = Some(format!("https://www.bilibili.com/video/{id}/"));
                }
            } else if segments.len() >= 3 && segments[0] == "bangumi" && segments[1] == "play" {
                let id = segments[2].trim_end_matches('/');
                if !id.is_empty() {
                    modal_id = Some(id.to_string());
                    canonical_video_url =
                        Some(format!("https://www.bilibili.com/bangumi/play/{id}"));
                }
            }

            for (k, v) in parsed.query_pairs() {
                match k.as_ref() {
                    "keyword" | "q" if !v.is_empty() => {
                        search_keyword = Some(v.into_owned());
                    }
                    "bvid" | "aid" if modal_id.is_none() && !v.is_empty() => {
                        modal_id = Some(v.into_owned());
                    }
                    _ => {}
                }
            }

            if canonical_video_url.is_none() {
                if let Some(ref id) = modal_id {
                    if id.starts_with("BV") || id.starts_with("av") {
                        canonical_video_url =
                            Some(format!("https://www.bilibili.com/video/{id}/"));
                    }
                }
            }
        }

        SiteKind::TencentVideo => {
            // e.g. https://v.qq.com/x/page/m0044abc123.html
            //      https://v.qq.com/x/cover/cid123/vid456.html
            //      https://v.qq.com/x/search/?q=keyword
            if let Some(last) = segments.last() {
                if let Some(stem) = last.strip_suffix(".html") {
                    if !stem.is_empty() {
                        modal_id = Some(stem.to_string());
                        canonical_video_url = Some(input.trim().to_string());
                    }
                }
            }
            for (k, v) in parsed.query_pairs() {
                match k.as_ref() {
                    "q" | "keyword" if !v.is_empty() => {
                        search_keyword = Some(v.into_owned());
                    }
                    "vid" if modal_id.is_none() && !v.is_empty() => {
                        modal_id = Some(v.into_owned());
                    }
                    _ => {}
                }
            }
            if canonical_video_url.is_none() {
                if let Some(ref vid) = modal_id {
                    canonical_video_url = Some(format!("https://v.qq.com/x/page/{vid}.html"));
                }
            }
        }

        SiteKind::Generic => {
            for (k, v) in parsed.query_pairs() {
                match k.as_ref() {
                    "v" | "id" | "video_id" if modal_id.is_none() && !v.is_empty() => {
                        modal_id = Some(v.into_owned());
                    }
                    "q" | "query" | "keyword" | "search_query"
                        if search_keyword.is_none() && !v.is_empty() =>
                    {
                        search_keyword = Some(v.into_owned());
                    }
                    _ => {}
                }
            }
            canonical_video_url = Some(input.trim().to_string());
        }
    }

    let referer = if site != SiteKind::Generic {
        site.default_referer().to_string()
    } else {
        format!("{}://{}/", parsed.scheme(), host)
    };

    Ok(ParsedVideoUrl {
        site,
        raw_url: input.trim().to_string(),
        host,
        search_keyword,
        modal_id,
        aid,
        search_type,
        canonical_video_url,
        referer,
    })
}

/// Backward-compatible wrapper.
pub fn parse_douyin_url(input: &str) -> Result<ParsedVideoUrl> {
    parse_video_url(input)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_douyin_search_modal_url() {
        let url = "https://www.douyin.com/search/AAA%E5%AE%87%E5%AE%99%E8%BE%B9%E8%A7%92%E6%96%99?aid=649a2b98-97cb-496c-82dc-a55f94f80a81&modal_id=7723612505989336370&type=general";
        let info = parse_douyin_url(url).unwrap();
        assert_eq!(info.site, SiteKind::Douyin);
        assert_eq!(info.host, "www.douyin.com");
        assert_eq!(info.search_keyword.as_deref(), Some("AAA宇宙边角料"));
        assert_eq!(info.modal_id.as_deref(), Some("7723612505989336370"));
        assert_eq!(
            info.canonical_video_url.as_deref(),
            Some("https://www.douyin.com/video/7723612505989336370")
        );
    }

    #[test]
    fn parses_direct_video_url() {
        let url = "https://www.douyin.com/video/7723612505989336370";
        let info = parse_douyin_url(url).unwrap();
        assert_eq!(info.site, SiteKind::Douyin);
        assert_eq!(info.modal_id.as_deref(), Some("7723612505989336370"));
        assert_eq!(info.search_keyword, None);
    }

    #[test]
    fn parses_bilibili_video_and_search_urls() {
        let v = parse_video_url("https://www.bilibili.com/video/BV1GJ411x7h7/?p=1").unwrap();
        assert_eq!(v.site, SiteKind::Bilibili);
        assert_eq!(v.modal_id.as_deref(), Some("BV1GJ411x7h7"));
        assert_eq!(
            v.canonical_video_url.as_deref(),
            Some("https://www.bilibili.com/video/BV1GJ411x7h7/")
        );
        assert_eq!(v.referer, "https://www.bilibili.com/");

        let s = parse_video_url("https://search.bilibili.com/all?keyword=Rust%E6%95%99%E7%A8%8B")
            .unwrap();
        assert_eq!(s.site, SiteKind::Bilibili);
        assert_eq!(s.search_keyword.as_deref(), Some("Rust教程"));
    }

    #[test]
    fn parses_tencent_video_urls() {
        let cover = parse_video_url("https://v.qq.com/x/cover/mzc00200test123/z0044vid789.html")
            .unwrap();
        assert_eq!(cover.site, SiteKind::TencentVideo);
        assert_eq!(cover.modal_id.as_deref(), Some("z0044vid789"));
        assert_eq!(cover.referer, "https://v.qq.com/");

        let search = parse_video_url("https://v.qq.com/x/search/?q=%E4%B8%89%E4%BD%93").unwrap();
        assert_eq!(search.site, SiteKind::TencentVideo);
        assert_eq!(search.search_keyword.as_deref(), Some("三体"));
    }

    #[test]
    fn parses_generic_video_url() {
        let g = parse_video_url("https://media.example.org/watch?v=demo42").unwrap();
        assert_eq!(g.site, SiteKind::Generic);
        assert_eq!(g.modal_id.as_deref(), Some("demo42"));
        assert_eq!(g.referer, "https://media.example.org/");
    }
}
