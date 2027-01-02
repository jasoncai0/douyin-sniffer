use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use douyin_sniffer::proxy::{ensure_ca_files, run_proxy, ActiveSessionContext};
use douyin_sniffer::quark::{detect_quark_cli, upload_to_quark};
use douyin_sniffer::remux::{remux_hls_url_to_mp4, remux_to_mp4};
use douyin_sniffer::sniffer::fetch_complete_stream;
use douyin_sniffer::storage::{MediaStore, SearchFilter};
use douyin_sniffer::url_parser::{parse_video_url, referer_for_stream_url};
use douyin_sniffer::workflow::{run_automated_capture, CaptureOptions};
use std::net::SocketAddr;
use std::path::PathBuf;
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(
    name = "douyin-sniffer",
    version,
    about = "Local HTTPS proxy video sniffer, Content-Range reassembler, FFmpeg MP4 remuxer, and SQLite FTS5 search CLI."
)]
struct Cli {
    /// Directory for CA certs, SQLite index, raw captured streams, and exported MP4s
    #[arg(long, default_value = "./data", global = true)]
    data_dir: PathBuf,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Generate local root CA certificate and key for HTTPS proxy capture
    InitCa,

    /// Parse a Douyin search/video URL and show extracted keyword, modal_id, and capture command
    ParseUrl {
        /// Douyin search or video URL
        url: String,
    },

    /// Automated end-to-end workflow: start proxy -> launch Chrome -> sniff video/audio tracks -> fetch full streams -> remux MP4
    Capture {
        /// Target Douyin search or video URL
        url: String,

        /// Optional proxy listen address (defaults to an automatic free local port)
        #[arg(long)]
        addr: Option<SocketAddr>,

        /// Optional explicit Chrome/Chromium binary path
        #[arg(long)]
        chrome_bin: Option<PathBuf>,

        /// Maximum seconds to wait for video/audio tracks to be sniffed
        #[arg(long, default_value_t = 45)]
        timeout: u64,

        /// Minimum total stream size in bytes to treat as real media (filters out tiny codec probes)
        #[arg(long, default_value_t = 500_000)]
        min_size: u64,

        /// Output MP4 file path
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Automatically upload the exported MP4 to Quark Drive after capture
        #[arg(long)]
        upload_quark: bool,

        /// Optional Quark Drive target folder FID (omit to use Quark Drive default)
        #[arg(long)]
        quark_parent_fid: Option<String>,

        /// Optional path to quark-drive.cjs (auto-detected if omitted)
        #[arg(long)]
        quark_cli: Option<PathBuf>,
    },

    /// Start the local HTTPS MITM proxy to sniff video streams and index metadata
    Proxy {
        /// Listen address for the local HTTP/HTTPS proxy
        #[arg(long, default_value = "127.0.0.1:8888")]
        addr: SocketAddr,

        /// Optional target Douyin URL to pre-tag captured streams with its modal_id and search keyword
        #[arg(long)]
        target_url: Option<String>,
    },

    /// List recently captured media streams
    List {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },

    /// Search captured media streams using SQLite FTS5 and structured filters
    Search {
        /// Full-text keyword (matches title, author, search_keyword, tags, modal_id, URL)
        #[arg(short, long)]
        query: Option<String>,

        /// Filter by exact Douyin modal_id / aweme_id
        #[arg(long)]
        modal_id: Option<String>,

        /// Filter by author substring
        #[arg(long)]
        author: Option<String>,

        /// Filter by Content-Type substring (e.g. video/mp4)
        #[arg(long)]
        content_type: Option<String>,

        /// Minimum received size in bytes
        #[arg(long)]
        min_size: Option<u64>,

        /// Only show streams whose full byte range is complete
        #[arg(long)]
        complete_only: bool,

        #[arg(long, default_value_t = 30)]
        limit: usize,
    },

    /// Update metadata tags for a captured stream to enrich search
    Tag {
        stream_id: String,
        #[arg(long)]
        modal_id: Option<String>,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        author: Option<String>,
        #[arg(long)]
        keyword: Option<String>,
        #[arg(long)]
        tags: Option<String>,
    },

    /// Download remaining bytes of a captured partial stream using its sniffed CDN URL
    Fetch {
        /// One or more captured stream_ids to fetch completely
        #[arg(required = true)]
        stream_ids: Vec<String>,
    },

    /// Export a captured stream (or separate video + audio streams) to standard MP4 via ffmpeg -c copy
    Export {
        /// Captured stream_id (or pass --modal-id instead)
        stream_id: Option<String>,

        /// Export the largest complete stream matching this modal_id
        #[arg(long)]
        modal_id: Option<String>,

        /// Optional separate audio stream_id for DASH/fMP4 dual-track muxing
        #[arg(long)]
        audio_stream_id: Option<String>,

        /// Output MP4 file path (defaults to <data_dir>/exports/<id>.mp4)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Automatically upload the exported MP4 to Quark Drive
        #[arg(long)]
        upload_quark: bool,

        /// Optional Quark Drive target folder FID (omit to use Quark Drive default)
        #[arg(long)]
        quark_parent_fid: Option<String>,

        /// Optional path to quark-drive.cjs (auto-detected if omitted)
        #[arg(long)]
        quark_cli: Option<PathBuf>,
    },

    /// Upload one or more local exported files to Quark Drive via the official CLI
    UploadQuark {
        /// Local file paths to upload
        #[arg(required = true)]
        files: Vec<PathBuf>,

        /// Optional Quark Drive target folder FID (omit to use Quark Drive default)
        #[arg(long)]
        parent_fid: Option<String>,

        /// Optional path to quark-drive.cjs (auto-detected if omitted)
        #[arg(long)]
        quark_cli: Option<PathBuf>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    let ca_dir = cli.data_dir.join("ca");
    let raw_dir = cli.data_dir.join("raw");
    let exports_dir = cli.data_dir.join("exports");
    let db_path = cli.data_dir.join("index.db");

    match cli.command {
        Commands::InitCa => {
            let (cert, key) = ensure_ca_files(&ca_dir)?;
            println!("CA certificate: {}", cert.display());
            println!("CA private key: {}", key.display());
            println!(
                "To trust on macOS for local debugging:\n  security add-trusted-cert -d -r trustRoot -k ~/Library/Keychains/login.keychain-db \"{}\"",
                cert.display()
            );
        }

        Commands::ParseUrl { url } => {
            let parsed = parse_video_url(&url)?;
            println!("{}", serde_json::to_string_pretty(&parsed)?);
            println!("\nNext step to capture automatically:");
            println!("  douyin-sniffer capture \"{}\"", parsed.raw_url);
        }

        Commands::Capture {
            url,
            addr,
            chrome_bin,
            timeout,
            min_size,
            output,
            upload_quark,
            quark_parent_fid,
            quark_cli,
        } => {
            let result = run_automated_capture(CaptureOptions {
                url,
                data_dir: cli.data_dir,
                proxy_addr: addr,
                chrome_bin,
                timeout_secs: timeout,
                min_media_bytes: min_size,
                output,
            })
            .await?;
            println!("{}", serde_json::to_string_pretty(&result)?);

            if upload_quark {
                let cli_path = detect_quark_cli(quark_cli.as_deref())?;
                let mp4_path = PathBuf::from(&result.output_mp4);
                let uploaded = upload_to_quark(
                    &cli_path,
                    &[mp4_path.as_path()],
                    quark_parent_fid.as_deref(),
                    None,
                    None,
                )
                .await?;
                println!("{}", serde_json::to_string_pretty(&uploaded)?);
            }
        }

        Commands::Proxy { addr, target_url } => {
            let store = MediaStore::open(&db_path)?;
            let initial_ctx = match target_url {
                Some(ref u) => {
                    let parsed = parse_video_url(u)?;
                    println!(
                        "Pre-tagged session: site={:?}, modal_id={:?}, keyword={:?}",
                        parsed.site, parsed.modal_id, parsed.search_keyword
                    );
                    ActiveSessionContext {
                        modal_id: parsed.modal_id.clone(),
                        search_keyword: parsed.search_keyword,
                        lock_context: parsed.modal_id.is_some(),
                    }
                }
                None => ActiveSessionContext::default(),
            };

            let shutdown = async {
                let _ = tokio::signal::ctrl_c().await;
            };
            run_proxy(addr, &ca_dir, store, raw_dir, initial_ctx, shutdown).await?;
        }

        Commands::List { limit } => {
            let store = MediaStore::open(&db_path)?;
            let records = store.list_streams(limit)?;
            print_records(&records);
        }

        Commands::Search {
            query,
            modal_id,
            author,
            content_type,
            min_size,
            complete_only,
            limit,
        } => {
            let store = MediaStore::open(&db_path)?;
            let records = store.search(&SearchFilter {
                query,
                modal_id,
                author,
                content_type,
                min_size,
                complete_only,
                limit,
            })?;
            print_records(&records);
        }

        Commands::Tag {
            stream_id,
            modal_id,
            title,
            author,
            keyword,
            tags,
        } => {
            let store = MediaStore::open(&db_path)?;
            match store.update_metadata(
                &stream_id,
                modal_id.as_deref(),
                title.as_deref(),
                author.as_deref(),
                keyword.as_deref(),
                tags.as_deref(),
            )? {
                Some(rec) => println!("{}", serde_json::to_string_pretty(&rec)?),
                None => bail!("stream_id not found: {stream_id}"),
            }
        }

        Commands::Fetch { stream_ids } => {
            let store = MediaStore::open(&db_path)?;
            for sid in stream_ids {
                let rec = fetch_complete_stream(&store, &sid).await?;
                println!(
                    "Fetched stream_id={} bytes={} complete={} path={}",
                    rec.stream_id, rec.received_bytes, rec.is_complete, rec.raw_path
                );
            }
        }

        Commands::Export {
            stream_id,
            modal_id,
            audio_stream_id,
            output,
            upload_quark,
            quark_parent_fid,
            quark_cli,
        } => {
            let store = MediaStore::open(&db_path)?;
            let record = if let Some(sid) = stream_id {
                store
                    .get_stream(&sid)?
                    .with_context(|| format!("stream_id not found: {sid}"))?
            } else if let Some(mid) = modal_id {
                let mut candidates = store.search(&SearchFilter {
                    modal_id: Some(mid.clone()),
                    complete_only: true,
                    limit: 50,
                    ..Default::default()
                })?;
                candidates.sort_by_key(|r| std::cmp::Reverse(r.received_bytes));
                candidates
                    .into_iter()
                    .next()
                    .with_context(|| format!("no complete stream found for modal_id={mid}"))?
            } else {
                bail!("provide either <stream_id> or --modal-id <id>");
            };

            let audio_path = match audio_stream_id {
                Some(aid) => {
                    let arec = store
                        .get_stream(&aid)?
                        .with_context(|| format!("audio_stream_id not found: {aid}"))?;
                    Some(PathBuf::from(arec.raw_path))
                }
                None => None,
            };

            let out_path = output.unwrap_or_else(|| {
                let stem = record
                    .modal_id
                    .as_deref()
                    .unwrap_or(&record.stream_id);
                exports_dir.join(format!("{stem}-{}.mp4", &record.stream_id[..8]))
            });

            let probe = if record.content_type.to_ascii_lowercase().contains("mpegurl")
                || record.url.to_ascii_lowercase().contains(".m3u8")
            {
                let referer = referer_for_stream_url(&record.url);
                remux_hls_url_to_mp4(
                    &record.url,
                    Some(&PathBuf::from(&record.raw_path)),
                    &referer,
                    &out_path,
                )
                .await?
            } else {
                remux_to_mp4(
                    &PathBuf::from(&record.raw_path),
                    audio_path.as_deref(),
                    &out_path,
                )
                .await?
            };

            store.set_exported_mp4(&record.stream_id, &out_path.to_string_lossy())?;
            println!("Exported MP4: {}", out_path.display());
            println!("{}", serde_json::to_string_pretty(&probe)?);

            if upload_quark {
                let cli_path = detect_quark_cli(quark_cli.as_deref())?;
                let uploaded = upload_to_quark(
                    &cli_path,
                    &[out_path.as_path()],
                    quark_parent_fid.as_deref(),
                    None,
                    None,
                )
                .await?;
                println!("{}", serde_json::to_string_pretty(&uploaded)?);
            }
        }

        Commands::UploadQuark {
            files,
            parent_fid,
            quark_cli,
        } => {
            let cli_path = detect_quark_cli(quark_cli.as_deref())?;
            let refs: Vec<&std::path::Path> = files.iter().map(|p| p.as_path()).collect();
            let uploaded =
                upload_to_quark(&cli_path, &refs, parent_fid.as_deref(), None, None).await?;
            println!("{}", serde_json::to_string_pretty(&uploaded)?);
        }
    }

    Ok(())
}

fn print_records(records: &[douyin_sniffer::storage::MediaStreamRecord]) {
    if records.is_empty() {
        println!("No captured media streams found.");
        return;
    }
    println!(
        "{:<24} {:<10} {:<12} {:<20} {:<16} {}",
        "STREAM_ID", "COMPLETE", "BYTES", "MODAL_ID", "CONTENT_TYPE", "KEYWORD/TITLE"
    );
    for r in records {
        let label = r
            .title
            .as_deref()
            .or(r.search_keyword.as_deref())
            .unwrap_or("-");
        println!(
            "{:<24} {:<10} {:<12} {:<20} {:<16} {}",
            r.stream_id,
            if r.is_complete { "yes" } else { "partial" },
            r.received_bytes,
            r.modal_id.as_deref().unwrap_or("-"),
            r.content_type.split(';').next().unwrap_or("-"),
            label
        );
    }
}
