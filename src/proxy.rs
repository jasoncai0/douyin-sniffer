use crate::sniffer::{is_media_response, record_media_payload};
use crate::storage::MediaStore;
use crate::url_parser::parse_douyin_url;
use anyhow::{Context, Result};
use http::{header, Request, Response};
use http_body_util::BodyExt;
use hudsucker::certificate_authority::RcgenAuthority;
use hudsucker::rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
};
use hudsucker::{Body, HttpContext, HttpHandler, Proxy, RequestOrResponse};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tracing::{info, warn};

#[derive(Debug, Clone, Default)]
pub struct ActiveSessionContext {
    pub modal_id: Option<String>,
    pub search_keyword: Option<String>,
    pub lock_context: bool,
}

#[derive(Clone)]
pub struct MediaSnifferHandler {
    pub store: MediaStore,
    pub raw_dir: PathBuf,
    pub session_ctx: Arc<Mutex<ActiveSessionContext>>,
    current_url: Option<String>,
    current_modal_id: Option<String>,
    current_keyword: Option<String>,
}

impl MediaSnifferHandler {
    pub fn new(
        store: MediaStore,
        raw_dir: PathBuf,
        session_ctx: Arc<Mutex<ActiveSessionContext>>,
    ) -> Self {
        Self {
            store,
            raw_dir,
            session_ctx,
            current_url: None,
            current_modal_id: None,
            current_keyword: None,
        }
    }
}

impl HttpHandler for MediaSnifferHandler {
    async fn handle_request(
        &mut self,
        _ctx: &HttpContext,
        req: Request<Body>,
    ) -> RequestOrResponse {
        let uri_str = req.uri().to_string();
        self.current_url = Some(uri_str.clone());

        // Extract Douyin modal_id / search_keyword from either the request URL or Referer header.
        let referer = req
            .headers()
            .get(header::REFERER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);

        let locked = self.session_ctx.lock().expect("session ctx poisoned").lock_context;
        if !locked {
            for candidate in [Some(uri_str.as_str()), referer.as_deref()]
                .into_iter()
                .flatten()
            {
                // Never overwrite page-level modal_id/keyword with media CDN stream query params (e.g. ?video_id=...).
                if is_media_response("", candidate) {
                    continue;
                }
                if let Ok(parsed) = parse_douyin_url(candidate) {
                    if parsed.modal_id.is_some() || parsed.search_keyword.is_some() {
                        let mut guard = self.session_ctx.lock().expect("session ctx poisoned");
                        if parsed.modal_id.is_some() {
                            guard.modal_id = parsed.modal_id.clone();
                        }
                        if parsed.search_keyword.is_some() {
                            guard.search_keyword = parsed.search_keyword.clone();
                        }
                    }
                }
            }
        }

        let guard = self.session_ctx.lock().expect("session ctx poisoned");
        self.current_modal_id = guard.modal_id.clone();
        self.current_keyword = guard.search_keyword.clone();

        RequestOrResponse::Request(req)
    }

    async fn handle_response(&mut self, _ctx: &HttpContext, res: Response<Body>) -> Response<Body> {
        let url = match self.current_url.as_deref() {
            Some(u) => u.to_string(),
            None => return res,
        };

        if !res.status().is_success() {
            return res;
        }

        let content_type = res
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        if !is_media_response(&content_type, &url) {
            return res;
        }

        let content_range = res
            .headers()
            .get(header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);

        let (parts, body) = res.into_parts();
        let collected = match body.collect().await {
            Ok(c) => c.to_bytes(),
            Err(err) => {
                warn!("failed collecting media body for {url}: {err}");
                return Response::from_parts(parts, Body::empty());
            }
        };

        match record_media_payload(
            &self.store,
            &self.raw_dir,
            &url,
            &content_type,
            content_range.as_deref(),
            &collected,
            self.current_modal_id.as_deref(),
            self.current_keyword.as_deref(),
        ) {
            Ok(rec) => {
                info!(
                    stream_id = %rec.stream_id,
                    received = rec.received_bytes,
                    total = ?rec.total_size,
                    complete = rec.is_complete,
                    modal_id = ?rec.modal_id,
                    "captured media segment"
                );
            }
            Err(err) => {
                warn!("failed recording media payload for {url}: {err}");
            }
        }

        Response::from_parts(parts, Body::from(collected))
    }
}

pub fn ensure_ca_files(ca_dir: &Path) -> Result<(PathBuf, PathBuf)> {
    std::fs::create_dir_all(ca_dir)?;
    let cert_path = ca_dir.join("douyin-sniffer-ca.crt");
    let key_path = ca_dir.join("douyin-sniffer-ca.key");

    if cert_path.exists() && key_path.exists() {
        return Ok((cert_path, key_path));
    }

    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "Douyin Sniffer Local Root CA");
    dn.push(DnType::OrganizationName, "Douyin Sniffer Local Dev");
    params.distinguished_name = dn;

    let key_pair = KeyPair::generate().context("failed generating CA key pair")?;
    let cert = params
        .self_signed(&key_pair)
        .context("failed self-signing CA cert")?;

    std::fs::write(&cert_path, cert.pem())?;
    std::fs::write(&key_path, key_pair.serialize_pem())?;

    Ok((cert_path, key_path))
}

pub fn load_rcgen_authority(cert_path: &Path, key_path: &Path) -> Result<RcgenAuthority> {
    let cert_pem = std::fs::read_to_string(cert_path)
        .with_context(|| format!("failed reading CA cert {}", cert_path.display()))?;
    let key_pem = std::fs::read_to_string(key_path)
        .with_context(|| format!("failed reading CA key {}", key_path.display()))?;

    let key_pair = KeyPair::from_pem(&key_pem).context("failed parsing CA private key PEM")?;
    let issuer = Issuer::from_ca_cert_pem(&cert_pem, key_pair)
        .context("failed parsing CA certificate PEM")?;

    Ok(RcgenAuthority::new(
        issuer,
        1_000,
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
}

pub async fn run_proxy(
    addr: SocketAddr,
    ca_dir: &Path,
    store: MediaStore,
    raw_dir: PathBuf,
    initial_ctx: ActiveSessionContext,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let (cert_path, key_path) = ensure_ca_files(ca_dir)?;
    let ca = load_rcgen_authority(&cert_path, &key_path)?;
    let session_ctx = Arc::new(Mutex::new(initial_ctx));
    let handler = MediaSnifferHandler::new(store, raw_dir, session_ctx);

    let proxy = Proxy::builder()
        .with_addr(addr)
        .with_ca(ca)
        .with_rustls_connector(rustls::crypto::aws_lc_rs::default_provider())
        .with_http_handler(handler)
        .with_graceful_shutdown(shutdown)
        .build()
        .context("failed building hudsucker proxy")?;

    info!(%addr, cert = %cert_path.display(), "local HTTPS sniffer proxy started");
    proxy.start().await.context("proxy exited with error")?;
    Ok(())
}
