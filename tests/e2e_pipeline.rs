use douyin_sniffer::proxy::{run_proxy, ActiveSessionContext};
use douyin_sniffer::remux::remux_to_mp4;
use douyin_sniffer::storage::{MediaStore, SearchFilter};
use douyin_sniffer::url_parser::parse_douyin_url;
use http::{header, Response, StatusCode};
use http_body_util::Full;
use hyper::body::Bytes;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use std::net::SocketAddr;
use std::sync::Arc;
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::oneshot;

const TEST_DOUYIN_URL: &str = "https://www.douyin.com/search/AAA%E5%AE%87%E5%AE%99%E8%BE%B9%E8%A7%92%E6%96%99?aid=649a2b98-97cb-496c-82dc-a55f94f80a81&modal_id=7723612505989336370&type=general";

#[tokio::test]
async fn end_to_end_proxy_range_reassembly_search_and_mp4_export() {
    let tmp = tempdir().unwrap();
    let sample_mp4 = tmp.path().join("source.mp4");

    // 1. Generate a real 1-second H.264 + AAC MP4 sample via ffmpeg.
    let status = Command::new("ffmpeg")
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=1:size=320x240:rate=24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ])
        .arg(&sample_mp4)
        .status()
        .await
        .expect("ffmpeg must be installed");
    assert!(status.success(), "failed generating sample mp4");

    let video_bytes = Arc::new(std::fs::read(&sample_mp4).unwrap());
    let total_len = video_bytes.len();
    assert!(total_len > 2000);

    // 2. Start local mock media server supporting HTTP 206 Partial Content.
    let media_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let media_addr = media_listener.local_addr().unwrap();
    let media_bytes = Arc::clone(&video_bytes);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = media_listener.accept().await else {
                break;
            };
            let data = Arc::clone(&media_bytes);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                    let data = Arc::clone(&data);
                    async move {
                        let total = data.len();
                        if let Some(range_hdr) = req.headers().get(header::RANGE) {
                            let s = range_hdr.to_str().unwrap().strip_prefix("bytes=").unwrap();
                            let (a, b) = s.split_once('-').unwrap();
                            let start: usize = a.parse().unwrap();
                            let end: usize = b.parse().unwrap();
                            let slice = Bytes::copy_from_slice(&data[start..=end]);
                            let resp = Response::builder()
                                .status(StatusCode::PARTIAL_CONTENT)
                                .header(header::CONTENT_TYPE, "video/mp4")
                                .header(
                                    header::CONTENT_RANGE,
                                    format!("bytes {start}-{end}/{total}"),
                                )
                                .body(Full::new(slice))
                                .unwrap();
                            Ok::<_, hyper::Error>(resp)
                        } else {
                            let resp = Response::builder()
                                .status(StatusCode::OK)
                                .header(header::CONTENT_TYPE, "video/mp4")
                                .body(Full::new(Bytes::copy_from_slice(&data)))
                                .unwrap();
                            Ok::<_, hyper::Error>(resp)
                        }
                    }
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    // 3. Pick a free local port and start our douyin-sniffer proxy.
    let probe_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr: SocketAddr = probe_listener.local_addr().unwrap();
    drop(probe_listener);

    let parsed = parse_douyin_url(TEST_DOUYIN_URL).unwrap();
    assert_eq!(parsed.search_keyword.as_deref(), Some("AAA宇宙边角料"));
    assert_eq!(parsed.modal_id.as_deref(), Some("7723612505989336370"));

    let store = MediaStore::open(&tmp.path().join("index.db")).unwrap();
    let ca_dir = tmp.path().join("ca");
    let raw_dir = tmp.path().join("raw");
    let (tx, rx) = oneshot::channel::<()>();

    let store_for_proxy = store.clone();
    let proxy_handle = tokio::spawn(async move {
        run_proxy(
            proxy_addr,
            &ca_dir,
            store_for_proxy,
            raw_dir,
            ActiveSessionContext {
                modal_id: parsed.modal_id,
                search_keyword: parsed.search_keyword,
                lock_context: true,
            },
            async {
                let _ = rx.await;
            },
        )
        .await
        .unwrap();
    });

    // Wait briefly for proxy listener to bind.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    // 4. Fetch the video in 3 out-of-order + overlapping Range chunks through the proxy.
    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::http(format!("http://{proxy_addr}")).unwrap())
        .build()
        .unwrap();

    let mid = total_len / 2;
    let url = format!("http://{media_addr}/video/tos/cn/sample.mp4?video_id=v0300fg10000test");

    // Chunk 1: second half first (out-of-order)
    let r1 = client
        .get(&url)
        .header(header::RANGE, format!("bytes={}-{}", mid, total_len - 1))
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::PARTIAL_CONTENT);
    let _ = r1.bytes().await.unwrap();

    // Chunk 2: first half with 128-byte overlap
    let r2 = client
        .get(&url)
        .header(header::RANGE, format!("bytes=0-{}", mid + 128))
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::PARTIAL_CONTENT);
    let _ = r2.bytes().await.unwrap();

    // 5. Verify search & reassembly in SQLite FTS5.
    let hits = store
        .search(&SearchFilter {
            query: Some("宇宙边角料".into()),
            modal_id: Some("7723612505989336370".into()),
            complete_only: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(hits.len(), 1);
    let rec = &hits[0];
    assert!(rec.is_complete);
    assert_eq!(rec.received_bytes as usize, total_len);

    // 6. Export captured raw stream to MP4 via ffmpeg -c copy and verify with ffprobe.
    let exported_mp4 = tmp.path().join("exported.mp4");
    let probe = remux_to_mp4(std::path::Path::new(&rec.raw_path), None, &exported_mp4)
        .await
        .unwrap();

    assert!(probe.format_name.contains("mp4"));
    assert!(probe.codecs.iter().any(|c| c == "h264"));
    assert!(probe.codecs.iter().any(|c| c == "aac"));
    assert!(probe.duration_secs.unwrap_or(0.0) >= 0.9);

    let _ = tx.send(());
    let _ = proxy_handle.await;
}
