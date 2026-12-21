//! Where presentations live: always in a hub. A client reaches one over HTTP - the configured
//! `--hub`, or this machine's own [`LocalHub`] - except the hub's own `/mcp`, which uses the
//! [`Site`] it is part of.

use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::Router;
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use crate::attachments::{self, LocalAttachment, LocalFiles};
use crate::bind::{BindTarget, Scope};
use crate::browser;
use crate::content::{self, Briefing};
use crate::http::{self, HttpConfig, RunningServer};
use crate::hub::{BriefingInfo, Hub, Origin, SWEEP_EVERY};
use crate::local_hub::LocalHub;
use crate::response::{BriefingOutcome, Outcome};
use crate::store::Staged;

/// What a caller learns after creating a briefing.
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Created {
    #[serde(rename = "briefingId")]
    pub id: String,
    pub url: String,
    pub scope: Scope,
    #[serde(default)]
    pub opened_browser: bool,
}

/// Best-effort machine name for the `source` label on briefings (computed once).
pub fn hostname() -> &'static str {
    static HOSTNAME: OnceLock<String> = OnceLock::new();
    HOSTNAME.get_or_init(|| {
        let from_env = std::env::var("HOSTNAME").ok();
        let from_file = || std::fs::read_to_string("/etc/hostname").ok();
        let from_command =
            || std::process::Command::new("hostname").output().ok().and_then(|o| String::from_utf8(o.stdout).ok());
        from_env
            .or_else(from_file)
            .or_else(from_command)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "local".into())
    })
}

/// A hub's server: the registry and how it is reached. Every entry point (CLI, MCP over stdio or
/// HTTP, the agent API) creates briefings through [`Site::create`], so they all share validation.
pub struct Site {
    pub hub: Arc<Hub>,
    pub config: HttpConfig,
    pub target: BindTarget,
    /// How far its links reach: the bound address's scope, unless a public origin fronts it.
    pub scope: Scope,
    /// Present only in authenticated HTTPS hub mode.
    pub auth: Option<Arc<crate::auth::AuthRuntime>>,
}

impl Site {
    /// Bind `target` on `port` (0 = ephemeral) and serve it. `public_origin` goes in briefing
    /// URLs when a reverse proxy fronts the hub (by default the bound address). `mcp` may add
    /// routes (an MCP service under `/mcp`) once the site exists.
    pub async fn start(
        hub: Arc<Hub>,
        target: BindTarget,
        port: u16,
        public_origin: Option<String>,
        mcp: impl FnOnce(&Arc<Site>) -> Option<Router<Arc<Site>>>,
    ) -> anyhow::Result<(Arc<Site>, RunningServer)> {
        let listener = http::bind(target.host, port)
            .await
            .map_err(|error| anyhow::anyhow!("{} bind failed: {error}", target.label))?;
        Self::serve(hub, target, listener, public_origin, mcp)
    }

    /// An embedded listener is invisible to the OS. Give local clients a private loopback
    /// endpoint for the same hub, but always generate links for the tailnet address.
    pub async fn start_embedded(
        hub: Arc<Hub>,
        listener: impl axum::serve::Listener<Addr = std::net::SocketAddr>,
        mcp: impl FnOnce(&Arc<Site>) -> Option<Router<Arc<Site>>>,
    ) -> anyhow::Result<(Arc<Site>, RunningServer)> {
        let target = BindTarget::tailnet(listener.local_addr()?.ip(), None);
        let local = BindTarget::local(None);
        let clients = http::bind(local.host, 0).await?;
        let addr = clients.local_addr()?;
        let (site, mut running) = Self::serve(hub, target, listener, None, mcp)?;
        let private = Arc::new(Site {
            hub: site.hub.clone(),
            config: HttpConfig::new(site.config.public_origin.clone(), local.host),
            target: local,
            scope: Scope::Tailnet,
            auth: None,
        });
        running.client_addr = addr;
        let task = http::serve_task(http::router(private, None), clients, running.shutdown.clone());
        Ok((site, running.with_background_task(task)))
    }

    fn serve(
        hub: Arc<Hub>,
        target: BindTarget,
        listener: impl axum::serve::Listener<Addr = std::net::SocketAddr>,
        public_origin: Option<String>,
        mcp: impl FnOnce(&Arc<Site>) -> Option<Router<Arc<Site>>>,
    ) -> anyhow::Result<(Arc<Site>, RunningServer)> {
        let port = listener.local_addr()?.port();
        let scope = if public_origin.is_some() { Scope::Hub } else { target.scope };
        let public_origin = public_origin
            .map(|origin| origin.trim_end_matches('/').to_string())
            .unwrap_or_else(|| http::origin_for(target.host, port));
        let config = HttpConfig::new(public_origin, target.host);
        let site = Arc::new(Site { hub, config, target, scope, auth: None });
        let running = http::serve_listener(http::router(site.clone(), mcp(&site)), listener)?;
        let sweeper = start_hub_sweeper(site.hub.clone(), running.shutdown.clone(), SWEEP_EVERY);
        Ok((site, running.with_background_task(sweeper)))
    }

    /// Start the dual-listener authenticated HTTPS hub:
    /// - `browser_port`: HTTPS with WebAuthn passkeys and browser sessions.
    /// - `agent_port`: mTLS HTTPS requiring an approved client certificate.
    ///
    /// Both share one `Hub`, one sweeper, and one hot-reloaded `AuthRuntime`.
    pub async fn start_authenticated(
        hub: Arc<Hub>,
        auth: Arc<crate::auth::AuthRuntime>,
        bind_ip: std::net::IpAddr,
        hostname: &str,
        browser_port: u16,
        agent_port: u16,
    ) -> anyhow::Result<(Arc<Site>, RunningServer, std::net::SocketAddr)> {
        let browser_tls = auth.browser_tls_config()?;
        let agent_tls = auth.agent_tls_config()?;
        let browser_tcp = http::bind(bind_ip, browser_port).await?;
        let agent_tcp = http::bind(bind_ip, agent_port).await?;
        let actual_browser_port = browser_tcp.local_addr()?.port();
        let actual_agent_addr = agent_tcp.local_addr()?;
        let actual_agent_port = actual_agent_addr.port();

        let browser_origin = format!("https://{hostname}:{actual_browser_port}");
        let agent_origin = format!("https://{hostname}:{actual_agent_port}");
        let target = BindTarget::explicit(bind_ip);
        let browser_site = Arc::new(Site {
            hub: hub.clone(),
            config: HttpConfig::new_strict(browser_origin.clone(), &browser_origin),
            target: target.clone(),
            scope: Scope::Hub,
            auth: Some(auth.clone()),
        });
        let agent_site = Arc::new(Site {
            hub,
            config: HttpConfig::new_strict(browser_origin, &agent_origin),
            target,
            scope: Scope::Hub,
            auth: Some(auth.clone()),
        });

        let browser_listener = crate::auth_http::TlsListener::new(browser_tcp, browser_tls)?;
        let agent_listener = crate::auth_http::TlsListener::new(agent_tcp, agent_tls)?;

        let shutdown = tokio_util::sync::CancellationToken::new();
        let b_sig = shutdown.clone();
        let b_router = http::browser_router(browser_site.clone(), auth.clone());
        let browser_task = tokio::spawn(async move {
            let server = axum::serve(
                browser_listener,
                b_router.into_make_service_with_connect_info::<crate::auth_http::TlsPeer>(),
            )
            .with_graceful_shutdown(async move { b_sig.cancelled().await });
            if let Err(error) = server.await {
                tracing::error!(%error, "authenticated browser HTTPS server stopped");
            }
        });

        let a_sig = shutdown.clone();
        let a_router = http::agent_router(agent_site, auth.clone());
        let agent_task = tokio::spawn(async move {
            let server = axum::serve(
                agent_listener,
                a_router.into_make_service_with_connect_info::<crate::auth_http::TlsPeer>(),
            )
            .with_graceful_shutdown(async move { a_sig.cancelled().await });
            if let Err(error) = server.await {
                tracing::error!(%error, "authenticated agent mTLS server stopped");
            }
        });

        let sweeper = start_hub_sweeper(browser_site.hub.clone(), shutdown.clone(), SWEEP_EVERY);
        // Poll devices.json mtime once per second so revocations abort active long-polls immediately.
        let r_sig = shutdown.clone();
        let r_auth = auth;
        let reloader = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            loop {
                tokio::select! {
                    _ = r_sig.cancelled() => break,
                    _ = interval.tick() => r_auth.refresh_devices_if_changed(),
                }
            }
        });

        let local_addr = std::net::SocketAddr::new(bind_ip, actual_browser_port);
        let running =
            RunningServer { local_addr, client_addr: local_addr, shutdown, task: browser_task, background: Vec::new() }
                .with_background_task(agent_task)
                .with_background_task(sweeper)
                .with_background_task(reloader);
        Ok((browser_site, running, actual_agent_addr))
    }

    /// Validate and register a presentation. Opening a browser is the creating [`Backend`]'s
    /// job, not the server's.
    pub async fn create(
        &self,
        presentation: Briefing,
        staged: Option<Staged>,
        origin: Origin,
    ) -> anyhow::Result<Created> {
        let validated = content::validate(&presentation)?;
        attachments::validate(&validated, staged.as_ref().map(|s| s.attachments.as_slice()).unwrap_or_default())?;
        let id = self.hub.create(validated, staged, origin)?;
        let url = self.config.briefing_url(&id);
        Ok(Created { id, url, scope: self.scope, opened_browser: false })
    }

    /// A briefing with its link.
    pub fn info(&self, id: &str) -> Option<BriefingInfo> {
        self.hub.info(id).map(|info| self.with_url(info))
    }

    /// Every briefing with its link.
    pub fn list(&self) -> Vec<BriefingInfo> {
        self.hub.list().into_iter().map(|info| self.with_url(info)).collect()
    }

    fn with_url(&self, mut info: BriefingInfo) -> BriefingInfo {
        info.url = Some(self.config.briefing_url(&info.id));
        info
    }
}

fn start_hub_sweeper(hub: Arc<Hub>, shutdown: CancellationToken, every: Duration) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(every) => hub.sweep(),
            }
        }
    })
}

const HUB_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const HUB_UPLOAD_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a configured hub may stay unreachable before a wait on it gives up: long enough to
/// ride through a restart or upgrade, short enough that a hub that is really gone surfaces as
/// an error.
const REMOTE_HUB_OUTAGE: Duration = Duration::from_secs(60);
/// How long to wait before trying a hub that went away mid-wait again.
const HUB_RETRY: Duration = Duration::from_millis(500);

#[derive(Debug, thiserror::Error)]
#[error("hub request timed out")]
struct HubRequestTimeout;

/// The transport failed: nothing listening at the hub's address, or the connection dropped before
/// the hub answered (it exited or was replaced mid-request), as opposed to an error from a hub
/// that answered.
#[derive(Debug, thiserror::Error)]
#[error("hub at {0} is not reachable")]
pub struct HubUnreachable(String);

type RequestBody = http_body_util::combinators::UnsyncBoxBody<bytes::Bytes, std::io::Error>;

/// What a request to the hub carries.
enum Payload {
    None,
    Json(serde_json::Value),
    /// A `multipart/form-data` body of `len` bytes, streamed.
    Multipart {
        boundary: String,
        body: RequestBody,
        len: u64,
    },
}

/// Distinguish TLS/certificate/identity failures (fatal — fail fast) from transient network
/// outages (`HubUnreachable` — retried during `wait`).
fn classify_transport_error(base: &str, error: &(dyn std::error::Error + 'static)) -> anyhow::Error {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(err) = cur {
        if err.is::<rustls::Error>()
            || err
                .downcast_ref::<std::io::Error>()
                .and_then(|io| io.get_ref())
                .is_some_and(|inner| inner.is::<rustls::Error>())
        {
            return anyhow::anyhow!("TLS/authentication error connecting to {base}: {err}");
        }
        let msg = err.to_string().to_lowercase();
        if msg.contains("invalid peer certificate")
            || msg.contains("unknown issuer")
            || msg.contains("certificate")
            || msg.contains("fatal alert")
            || msg.contains("tls alert")
            || msg.contains("handshake failure")
        {
            return anyhow::anyhow!("TLS/authentication error connecting to {base}: {err}");
        }
        cur = err.source();
    }
    HubUnreachable(base.to_string()).into()
}

/// Minimal HTTP(S) client for the hub API: hyper + rustls with bundled webpki roots, so the
/// binary cross-compiles without platform TLS frameworks. Clones share one connection pool.
#[derive(Clone)]
pub struct RemoteBackend {
    client: hyper_util::client::legacy::Client<
        hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>,
        RequestBody,
    >,
    base: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoteError {
    error: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoteList {
    briefings: Vec<BriefingInfo>,
}

impl RemoteBackend {
    pub fn new(base: &str) -> anyhow::Result<Self> {
        Self::new_with_tls(base, None)
    }

    pub fn new_with_tls(base: &str, tls: Option<&crate::auth::ClientTlsConfig>) -> anyhow::Result<Self> {
        crate::tls::init();
        let https = match tls {
            Some(cfg) => {
                let tls_config = crate::auth::build_client_tls_config(cfg)?;
                hyper_rustls::HttpsConnectorBuilder::new()
                    .with_tls_config(tls_config)
                    .https_only()
                    .enable_http1()
                    .build()
            }
            None => hyper_rustls::HttpsConnectorBuilder::new()
                .with_provider_and_webpki_roots(crate::tls::ring_provider())?
                .https_or_http()
                .enable_http1()
                .build(),
        };
        let client = hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new()).build(https);
        Ok(Self { client, base: base.trim_end_matches('/').to_string() })
    }

    async fn request(
        &self,
        method: ::http::Method,
        path: &str,
        payload: Payload,
        timeout: Duration,
    ) -> anyhow::Result<serde_json::Value> {
        use http_body_util::BodyExt;
        let uri: ::http::Uri = format!("{}{path}", self.base).parse()?;
        let mut request = ::http::Request::builder()
            .method(method)
            .uri(uri)
            .header(::http::header::ACCEPT, "application/json")
            .header(crate::protocol::HEADER, crate::protocol::PROTOCOL.to_string());
        let full = |bytes: Vec<u8>| {
            http_body_util::Full::new(bytes::Bytes::from(bytes)).map_err(|never| match never {}).boxed_unsync()
        };
        let body = match payload {
            Payload::None => full(Vec::new()),
            Payload::Json(value) => {
                request = request.header(::http::header::CONTENT_TYPE, "application/json");
                full(serde_json::to_vec(&value)?)
            }
            Payload::Multipart { boundary, body, len } => {
                request = request
                    .header(::http::header::CONTENT_TYPE, format!("multipart/form-data; boundary={boundary}"))
                    .header(::http::header::CONTENT_LENGTH, len);
                body
            }
        };
        let request = request.body(body)?;
        let response = tokio::time::timeout(timeout, self.client.request(request))
            .await
            .map_err(|_| HubRequestTimeout)?
            .map_err(|error| classify_transport_error(&self.base, &error))?;
        let status = response.status();
        // A proxy in front of a hub that is down or restarting answers for it: the hub is
        // unreachable, not speaking some other protocol. The hub itself never sends these.
        if matches!(
            status,
            ::http::StatusCode::BAD_GATEWAY
                | ::http::StatusCode::SERVICE_UNAVAILABLE
                | ::http::StatusCode::GATEWAY_TIMEOUT
        ) {
            return Err(HubUnreachable(self.base.clone()).into());
        }
        // Handle auth rejections before protocol version negotiation so 401/403 from mTLS or
        // auth middleware are never misreported as a protocol mismatch or retried as an outage.
        if matches!(status, ::http::StatusCode::UNAUTHORIZED | ::http::StatusCode::FORBIDDEN) {
            let bytes = response.into_body().collect().await.map(|b| b.to_bytes()).unwrap_or_default();
            let detail =
                serde_json::from_slice::<RemoteError>(&bytes).map(|e| e.error).unwrap_or_else(|_| status.to_string());
            anyhow::bail!("hub {} rejected client authentication ({status}): {detail}", self.base);
        }
        // A response in another protocol has shapes this client would misread, so stop here
        // with both versions named. A 426 carries the hub's own explanation instead.
        let hub_protocol = response.headers().get(crate::protocol::HEADER).and_then(|v| v.to_str().ok());
        if status != ::http::StatusCode::UPGRADE_REQUIRED
            && let Err(error) = crate::protocol::check_hub(hub_protocol, &self.base)
        {
            anyhow::bail!(error);
        }
        let bytes = response.into_body().collect().await.map_err(|_| HubUnreachable(self.base.clone()))?.to_bytes();
        let value = if bytes.is_empty() { serde_json::Value::Null } else { serde_json::from_slice(&bytes)? };
        if status.is_success() {
            return Ok(value);
        }
        if status == ::http::StatusCode::NOT_FOUND {
            return Err(NotFound.into());
        }
        let detail =
            serde_json::from_value::<RemoteError>(value.clone()).map(|e| e.error).unwrap_or_else(|_| value.to_string());
        // A 400 is the hub rejecting the presentation: its message is what the caller must fix.
        if status == ::http::StatusCode::BAD_REQUEST {
            anyhow::bail!("{detail}");
        }
        anyhow::bail!("hub returned {status}: {detail}")
    }

    pub async fn create(
        &self,
        presentation: Briefing,
        attachments: Vec<LocalAttachment>,
        origin: Origin,
    ) -> anyhow::Result<Created> {
        let request = serde_json::to_value(http::CreateRequest { presentation, origin })?;
        let (payload, timeout) = if attachments.is_empty() {
            (Payload::Json(request), HUB_REQUEST_TIMEOUT)
        } else {
            let (payload, len) = multipart(&request, attachments)?;
            // Allow for a slow uplink: a video can be gigabytes.
            (payload, HUB_UPLOAD_TIMEOUT + Duration::from_secs(len / UPLOAD_BYTES_PER_SEC))
        };
        let value = self.request(::http::Method::POST, "/agent/briefings", payload, timeout).await?;
        Ok(serde_json::from_value(value)?)
    }

    /// Wait up to `timeout` for the briefing to finish, retrying while the hub is unreachable
    /// for up to `outage` at a time: a restarted hub reloads its records, so the wait goes on.
    pub async fn wait(&self, id: &str, timeout: Duration, outage: Duration) -> anyhow::Result<Outcome> {
        self.wait_with_limits(id, timeout, outage, http::MAX_WAIT, HUB_REQUEST_TIMEOUT).await
    }

    async fn wait_with_limits(
        &self,
        id: &str,
        timeout: Duration,
        outage: Duration,
        max_slice: Duration,
        request_timeout: Duration,
    ) -> anyhow::Result<Outcome> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut unreachable_since = None;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Ok(Outcome::Pending);
            }
            let slice = remaining.min(max_slice);
            let path = format!("/agent/briefings/{id}/wait?timeout_secs={}", slice.as_secs().max(1));
            let value = match self.request(::http::Method::GET, &path, Payload::None, slice + request_timeout).await {
                Ok(value) => value,
                // A remote long-poll can outlive one HTTP request even though the briefing is
                // still valid on the hub. Treat transport timeouts as "still pending" and
                // reconnect instead of losing the briefing id.
                Err(error) if error.is::<HubRequestTimeout>() => continue,
                Err(error) if error.is::<HubUnreachable>() => {
                    let since = *unreachable_since.get_or_insert_with(tokio::time::Instant::now);
                    if since.elapsed() >= outage {
                        return Err(error);
                    }
                    tracing::debug!("{error}; retrying");
                    tokio::time::sleep(HUB_RETRY.min(remaining)).await;
                    continue;
                }
                Err(error) => return Err(error),
            };
            unreachable_since = None;
            match serde_json::from_value::<BriefingOutcome>(value)?.outcome {
                Outcome::Pending => continue,
                done => return Ok(done),
            }
        }
    }

    pub async fn cancel(&self, id: &str) -> anyhow::Result<bool> {
        let value = self
            .request(::http::Method::POST, &format!("/agent/briefings/{id}/cancel"), Payload::None, HUB_REQUEST_TIMEOUT)
            .await?;
        Ok(value["cancelled"].as_bool().unwrap_or(false))
    }

    pub async fn info(&self, id: &str) -> anyhow::Result<Option<BriefingInfo>> {
        match self
            .request(::http::Method::GET, &format!("/agent/briefings/{id}"), Payload::None, HUB_REQUEST_TIMEOUT)
            .await
        {
            Ok(value) => Ok(Some(serde_json::from_value(value)?)),
            Err(error) if error.is::<NotFound>() => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub async fn list(&self) -> anyhow::Result<Vec<BriefingInfo>> {
        let value = self.request(::http::Method::GET, "/agent/briefings", Payload::None, HUB_REQUEST_TIMEOUT).await?;
        let list: RemoteList = serde_json::from_value(value)?;
        Ok(list.briefings)
    }
}

/// The slowest upload a create waits for.
const UPLOAD_BYTES_PER_SEC: u64 = 256 * 1024;

/// A multipart create: the request, then each attachment read from disk as it is sent.
fn multipart(request: &serde_json::Value, attachments: Vec<LocalAttachment>) -> anyhow::Result<(Payload, u64)> {
    use futures_util::{StreamExt, TryStreamExt};
    use http_body_util::BodyExt;
    use tokio::io::AsyncReadExt;
    enum Part {
        Bytes(bytes::Bytes),
        File(LocalAttachment),
    }
    let boundary = format!("briefing-{}", crate::hub::random_token(18));
    let header = |name: &str, content_type: &str| {
        let filename = if name == http::CREATE_PART { String::new() } else { format!("; filename=\"{name}\"") };
        bytes::Bytes::from(format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"{filename}\r\nContent-Type: {content_type}\r\n\r\n"
        ))
    };
    let mut parts = vec![
        Part::Bytes(header(http::CREATE_PART, "application/json")),
        Part::Bytes(serde_json::to_vec(request)?.into()),
    ];
    for attachment in attachments {
        parts.push(Part::Bytes(bytes::Bytes::from_static(b"\r\n")));
        parts.push(Part::Bytes(header(&attachment.name, "application/octet-stream")));
        parts.push(Part::File(attachment));
    }
    parts.push(Part::Bytes(bytes::Bytes::from(format!("\r\n--{boundary}--\r\n"))));
    let len = parts
        .iter()
        .map(|part| match part {
            Part::Bytes(bytes) => bytes.len() as u64,
            Part::File(attachment) => attachment.len,
        })
        .sum();
    let stream = futures_util::stream::iter(parts)
        .map(|part| match part {
            Part::Bytes(bytes) => futures_util::stream::once(async { Ok(bytes) }).boxed(),
            // Exactly the length announced: a file that changed since is cut off or comes up
            // short, and a short body fails the request.
            Part::File(attachment) => futures_util::stream::once(tokio::fs::File::open(attachment.path))
                .map_ok(move |file| tokio_util::io::ReaderStream::new(file.take(attachment.len)))
                .try_flatten()
                .boxed(),
        })
        .flatten()
        .map_ok(http_body::Frame::data);
    let body = http_body_util::StreamBody::new(stream).boxed_unsync();
    Ok((Payload::Multipart { boundary, body, len }, len))
}

/// The hub answered 404.
#[derive(Debug, thiserror::Error)]
#[error("briefing not found on the hub")]
struct NotFound;

/// How a client reaches its hub.
pub enum BackendKind {
    /// Over HTTP at a configured URL (`--hub`).
    Remote(RemoteBackend),
    /// Over HTTP to this machine's own hub, started on demand.
    Local(LocalHub),
    /// In-process: the hub's own `/mcp` uses the site it is part of.
    Site(Arc<Site>),
}

/// How a client process creates and follows briefings: a [`BackendKind`] plus what this
/// machine does once one is created. Opening the browser lives here, not on the server, so a
/// headless hub never opens one.
pub struct Backend {
    kind: BackendKind,
    open_browser: bool,
}

/// How many times in a row restarting it may fail (about 10 s): the hub it replaces can still
/// hold the port while it shuts down.
const LOCAL_HUB_RESTARTS: u32 = 20;

impl Backend {
    pub fn new(kind: BackendKind, open_browser: bool) -> Self {
        Self { kind, open_browser }
    }

    /// A connection to the hub, starting this machine's hub first if it is not running.
    async fn connect(&self) -> anyhow::Result<Conn<'_>> {
        Ok(match &self.kind {
            BackendKind::Remote(remote) => Conn::Http(remote.clone()),
            BackendKind::Local(local) => Conn::Http(RemoteBackend::new(&local.origin().await?)?),
            BackendKind::Site(site) => Conn::Site(site),
        })
    }

    /// Create a briefing and, when configured, try to open it in this machine's browser. The
    /// briefing is live either way, so a failed opener is only a warning: the caller still has
    /// the link to show. Local images and videos in its Markdown are read from this machine, with relative
    /// paths taken from `image_dir`; the hub's own `/mcp` never reads them.
    pub async fn create(
        &self,
        mut presentation: Briefing,
        image_dir: &Path,
        origin: Origin,
    ) -> anyhow::Result<Created> {
        let files = match self.kind {
            BackendKind::Site(_) => LocalFiles::Refused,
            _ => LocalFiles::From(image_dir.to_path_buf()),
        };
        let attachments = attachments::collect(&mut presentation, &files)?;
        let mut created = match self.connect().await? {
            Conn::Http(remote) => remote.create(presentation, attachments, origin).await?,
            // Never any: local files are refused above.
            Conn::Site(site) => site.create(presentation, None, origin).await?,
        };
        if self.open_browser {
            match browser::open_url(&created.url).await {
                Ok(opened) => created.opened_browser = opened,
                Err(error) => tracing::warn!(error = format!("{error:#}"), "could not open the browser"),
            }
        }
        Ok(created)
    }

    /// Wait up to `timeout` for the briefing to finish. This machine's hub may exit or be
    /// replaced mid-wait; it reloads its records when it starts again, so keep waiting on it.
    pub async fn wait(&self, id: &str, timeout: Duration) -> anyhow::Result<Outcome> {
        let local = match &self.kind {
            BackendKind::Remote(remote) => return remote.wait(id, timeout, REMOTE_HUB_OUTAGE).await,
            BackendKind::Site(site) => return Ok(site.hub.wait(id, timeout).await?),
            BackendKind::Local(local) => local,
        };
        let deadline = tokio::time::Instant::now() + timeout;
        let mut failed_restarts = 0;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let remote = match local.origin().await.and_then(|origin| RemoteBackend::new(&origin)) {
                Ok(remote) => remote,
                Err(error) if failed_restarts < LOCAL_HUB_RESTARTS => {
                    tracing::debug!(error = format!("{error:#}"), "this machine's hub is not back yet");
                    failed_restarts += 1;
                    tokio::time::sleep(HUB_RETRY).await;
                    continue;
                }
                Err(error) => return Err(error),
            };
            failed_restarts = 0;
            // This machine's hub may need starting again, which only re-finding it does.
            match remote.wait(id, remaining, Duration::ZERO).await {
                Err(error) if error.is::<HubUnreachable>() => tokio::time::sleep(HUB_RETRY).await,
                result => return result,
            }
        }
    }

    pub async fn cancel(&self, id: &str) -> anyhow::Result<bool> {
        match self.connect().await? {
            Conn::Http(remote) => remote.cancel(id).await,
            Conn::Site(site) => Ok(site.hub.cancel(id)?),
        }
    }

    pub async fn info(&self, id: &str) -> anyhow::Result<Option<BriefingInfo>> {
        match self.connect().await? {
            Conn::Http(remote) => remote.info(id).await,
            Conn::Site(site) => Ok(site.info(id)),
        }
    }

    pub async fn list(&self) -> anyhow::Result<Vec<BriefingInfo>> {
        match self.connect().await? {
            Conn::Http(remote) => remote.list().await,
            Conn::Site(site) => Ok(site.list()),
        }
    }
}

enum Conn<'a> {
    Http(RemoteBackend),
    Site(&'a Arc<Site>),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::HubConfig;
    use serde_json::json;

    #[tokio::test]
    async fn background_sweeper_expires_records() {
        let hub =
            Arc::new(Hub::new(HubConfig { finished_ttl: Duration::ZERO, active_ttl: Duration::ZERO, store: None }));
        let created = hub.create(content::demo(), None, Origin::default()).unwrap();
        let shutdown = CancellationToken::new();
        let task = start_hub_sweeper(hub.clone(), shutdown.clone(), Duration::from_millis(10));

        tokio::time::timeout(Duration::from_secs(1), async {
            while hub.status(&created).is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        shutdown.cancel();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn remote_wait_retries_hub_request_timeouts() {
        crate::tls::init();
        let hub = Arc::new(Hub::new(HubConfig::default()));
        let (site, running) = Site::start(hub, BindTarget::local(None), 0, None, |_| None).await.unwrap();
        let origin = site.config.public_origin.clone();
        let remote = RemoteBackend::new(&origin).unwrap();
        let created = remote.create(content::demo(), Vec::new(), Origin::source("test")).await.unwrap();

        let (submit_origin, id) = (origin.clone(), created.id.clone());
        let submitter = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            submit(&submit_origin, &id, "retried").await;
        });

        let outcome = remote
            .wait_with_limits(
                &created.id,
                Duration::from_secs(2),
                Duration::ZERO,
                Duration::from_millis(25),
                Duration::from_millis(5),
            )
            .await
            .unwrap();
        match outcome {
            Outcome::Completed { feedback } => assert_eq!(feedback.notes, vec!["retried"]),
            other => panic!("unexpected {other:?}"),
        }
        submitter.await.unwrap();
        running.stop().await;
    }

    /// Submit the demo briefing `id` through the page API with one note.
    async fn submit(origin: &str, id: &str, note: &str) {
        let response = reqwest::Client::new()
            .post(format!("{origin}/api/{id}/complete"))
            .header("origin", origin)
            .header(crate::protocol::HEADER, crate::protocol::PROTOCOL.to_string())
            .json(&{
                let mut body = crate::response::blank_submission(&content::demo());
                body["notes"] = json!([note]);
                body
            })
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    /// A configured hub restarting mid-wait: first nothing listens, then a proxy answers 502 for
    /// it, then the hub is back on the same port with its records. The wait carries on.
    #[tokio::test]
    async fn remote_wait_rides_through_a_hub_restart() {
        crate::tls::init();
        let port = free_port();
        let hub = Arc::new(Hub::new(HubConfig::default()));
        let (site, running) = Site::start(hub.clone(), BindTarget::local(None), port, None, |_| None).await.unwrap();
        let origin = site.config.public_origin.clone();
        let remote = RemoteBackend::new(&origin).unwrap();
        let created = remote.create(content::demo(), Vec::new(), Origin::source("test")).await.unwrap();
        running.stop().await;

        let (restart_origin, id) = (origin.clone(), created.id.clone());
        let restarter = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let listener = http::bind(std::net::Ipv4Addr::LOCALHOST.into(), port).await.unwrap();
            let router = axum::Router::new().fallback(|| async { ::http::StatusCode::BAD_GATEWAY });
            let proxy = tokio::spawn(async move { axum::serve(listener, router).await });
            tokio::time::sleep(Duration::from_millis(1200)).await;
            proxy.abort();
            let _ = proxy.await;
            let (_, running) = Site::start(hub, BindTarget::local(None), port, None, |_| None).await.unwrap();
            submit(&restart_origin, &id, "after restart").await;
            running
        });

        let outcome = remote
            .wait_with_limits(
                &created.id,
                Duration::from_secs(10),
                Duration::from_secs(5),
                Duration::from_secs(1),
                Duration::from_secs(1),
            )
            .await
            .unwrap();
        match outcome {
            Outcome::Completed { feedback } => assert_eq!(feedback.notes, vec!["after restart"]),
            other => panic!("unexpected {other:?}"),
        }
        restarter.await.unwrap().stop().await;
    }

    /// A hub that stays gone past the outage allowance ends the wait with an error.
    #[tokio::test]
    async fn remote_wait_gives_up_on_a_hub_that_stays_gone() {
        crate::tls::init();
        let remote = RemoteBackend::new(&format!("http://127.0.0.1:{}", free_port())).unwrap();
        let error = remote
            .wait_with_limits(
                "gone",
                Duration::from_secs(10),
                Duration::from_millis(600),
                Duration::from_secs(1),
                Duration::from_secs(1),
            )
            .await
            .unwrap_err();
        assert!(error.is::<HubUnreachable>(), "{error:#}");
    }
}
