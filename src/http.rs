//! HTTP surface: the browser briefing page + its API, and (in hub mode) the dashboard, the
//! agent API, and an MCP endpoint used by remote harnesses.
//!
//! There is no authentication: the hub needs a trusted network or an authenticating reverse
//! proxy with no untrusted direct access. Every briefing URL carries its unguessable id as its
//! capability.
//! Host and Origin checks guard against DNS rebinding and cross-site requests.

use std::borrow::Cow;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Extension, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::assets;
use crate::attachments::{self, MAX_ATTACHMENTS, MAX_HUB_BYTES};
use crate::backend::Site;
use crate::content::{self, Briefing};
use crate::hub::{DraftSave, HubError, Origin, random_token};
use crate::protocol;
use crate::response::BriefingOutcome;

/// Browser submission cap: 500 annotations of 2 KB quote + 4 KB comment plus notes fits well inside.
pub const MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_AGENT_REQUEST_BYTES: usize = content::MAX_PRESENTATION_BYTES + 64 * 1024;
pub const MAX_WAIT: Duration = Duration::from_secs(600);
pub const DEFAULT_WAIT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct HttpConfig {
    /// Origin used to build briefing URLs, e.g. `http://127.0.0.1:41234` or `https://briefings.example`.
    pub public_origin: String,
    /// Authorities accepted by every route, already split: an entry without a port accepts any
    /// port, an entry carrying one must match it exactly.
    allowed: Vec<(String, Option<u16>)>,
    /// True in authenticated HTTPS mode: pin exact origin (no plain-HTTP bound-IP fallback)
    /// and serve attachments with `private, no-store`.
    pub strict_auth: bool,
}

/// How `url` - and so rmcp and every briefing URL - spells an IP host: an IPv6 literal bracketed
/// and hex-compressed (`::ffff:127.0.0.1` becomes `[::ffff:7f00:1]`), IPv4 as written.
fn canonical_host(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(ip) => url::Host::<String>::Ipv4(ip).to_string(),
        IpAddr::V6(ip) => url::Host::<String>::Ipv6(ip).to_string(),
    }
}

/// An authority split at the last `:` outside a bracketed IPv6 literal. `None` when the port is
/// not bare decimal digits in range (`u16::from_str` alone would accept a leading `+`).
fn split_port(authority: &str) -> Option<(&str, Option<u16>)> {
    let tail = authority.rfind(']').map_or(0, |end| end + 1);
    let Some(colon) = authority[tail..].rfind(':') else { return Some((authority, None)) };
    let (host, port) = authority.split_at(tail + colon);
    let port = &port[1..];
    if !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some((host, Some(port.parse().ok()?)))
}

impl HttpConfig {
    /// Accept the host we bind on and, when `public_origin` names another host (a reverse
    /// proxy), that one too.
    pub fn new(public_origin: String, bind_host: IpAddr) -> Self {
        let bind_host = canonical_host(bind_host);
        let mut allowed = vec![(bind_host.clone(), None)];
        if let Ok(url) = url::Url::parse(&public_origin)
            && let Some(host) = url.host_str()
            && !host.eq_ignore_ascii_case(&bind_host)
        {
            allowed.push((host.to_string(), url.port()));
        }
        Self { public_origin, allowed, strict_auth: false }
    }

    /// Strict HTTPS mode: only the exact `public_origin` authority is allowed (and `listener_origin`
    /// when a separate agent port serves the machine API). No plain-HTTP bound-IP fallback.
    pub fn new_strict(public_origin: String, listener_origin: &str) -> Self {
        let mut allowed = Vec::new();
        if let Ok(url) = url::Url::parse(listener_origin)
            && let Some(host) = url.host_str()
        {
            allowed.push((host.to_string(), url.port()));
        }
        Self { public_origin, allowed, strict_auth: true }
    }

    /// The allow-list as authority strings, for consumers that keep their own copy (rmcp's
    /// `with_allowed_hosts`).
    pub fn allowed_hosts(&self) -> Vec<String> {
        self.allowed
            .iter()
            .map(|(host, port)| match port {
                Some(port) => format!("{host}:{port}"),
                None => host.clone(),
            })
            .collect()
    }

    pub fn host_allowed(&self, host: &str) -> bool {
        let Some((host, port)) = split_port(host.trim()) else { return false };
        // Equivalent IPv6 spellings must agree with URL/rmcp canonicalization, so the bracketed
        // form goes through `url`'s own parser. Nothing else in the authority may be
        // reinterpreted: `Host::parse` would apply IDNA and IPv4 shorthand to a bare host.
        let host = if host.starts_with('[') {
            let Ok(parsed @ url::Host::Ipv6(_)) = url::Host::parse(host) else { return false };
            Cow::Owned(parsed.to_string())
        } else {
            Cow::Borrowed(host)
        };
        self.matches(&host, port)
    }

    /// Whether a browser `Origin` is this hub's own: exactly the public origin (scheme, host, and
    /// port), or the bound address over plain HTTP on the port this request arrived on
    /// (`request_host`, its `Host` header). Another site on the same host but another port is
    /// another origin.
    pub fn origin_allowed(&self, origin: &str, request_host: Option<&str>) -> bool {
        let Ok(url) = url::Url::parse(origin.trim()) else {
            return false;
        };
        let public = url::Url::parse(&self.public_origin).map(|public| public.origin());
        if public.is_ok_and(|public| public == url.origin()) {
            return true;
        }
        if self.strict_auth {
            return false;
        }
        // `url` already canonicalizes the host, so this skips `host_allowed`'s normalization.
        let bound = &self.allowed[0].0;
        let arrived_on = request_host.and_then(|host| split_port(host.trim())).map(|(_, port)| port.unwrap_or(80));
        url.scheme() == "http"
            && url.host_str().is_some_and(|host| host.eq_ignore_ascii_case(bound))
            && url.port_or_known_default().is_some_and(|port| Some(port) == arrived_on)
    }

    /// A canonical host and port against the allow-list.
    fn matches(&self, host: &str, port: Option<u16>) -> bool {
        self.allowed.iter().any(|(allowed, allowed_port)| {
            allowed.eq_ignore_ascii_case(host) && (allowed_port.is_none() || *allowed_port == port)
        })
    }

    pub fn briefing_url(&self, id: &str) -> String {
        format!("{}/briefing/{id}", self.public_origin.trim_end_matches('/'))
    }
}

type AppState = Arc<Site>;

fn text(status: StatusCode, body: &'static str) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store"), (header::X_CONTENT_TYPE_OPTIONS, "nosniff")], body).into_response()
}

fn json_response(status: StatusCode, value: Value) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store"), (header::X_CONTENT_TYPE_OPTIONS, "nosniff")], Json(value))
        .into_response()
}

impl IntoResponse for HubError {
    fn into_response(self) -> Response {
        let status = match self {
            HubError::NotFound => StatusCode::NOT_FOUND,
            HubError::AlreadyFinished(_) => StatusCode::CONFLICT,
            HubError::Invalid(_) => StatusCode::BAD_REQUEST,
            HubError::Storage(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        json_response(status, json!({"error": self.to_string()}))
    }
}

/// The protocol a request speaks (see [`crate::protocol`]).
#[derive(Clone, Copy)]
struct Protocol(u32);

/// Negotiate the protocol: requests outside what this hub translates get a 426 naming both
/// versions. Every response names the protocol it is written in: the request's, which the
/// handlers translate to, or the hub's own on a 426.
async fn protocol_layer(mut request: Request<Body>, next: Next) -> Response {
    let header = request.headers().get(protocol::HEADER).and_then(|v| v.to_str().ok());
    let (version, mut response) = match protocol::requested(header) {
        Ok(version) => {
            request.extensions_mut().insert(Protocol(version));
            (version, next.run(request).await)
        }
        Err(error) => (protocol::PROTOCOL, json_response(StatusCode::UPGRADE_REQUIRED, json!({"error": error}))),
    };
    response.headers_mut().insert(protocol::HEADER, HeaderValue::from(version));
    response
}

async fn check_host(State(state): State<AppState>, request: Request<Body>, next: Next) -> Response {
    let host = request.headers().get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
    if !state.config.host_allowed(host) {
        return text(StatusCode::FORBIDDEN, "Forbidden");
    }
    next.run(request).await
}

/// Liveness plus this hub's instance id, which a client matches against the hub file before
/// trusting it. Never the control secret.
async fn healthz() -> Response {
    let instance = &crate::local_hub::identity().instance;
    json_response(StatusCode::OK, json!({"ok": true, "version": env!("BRIEFING_VERSION"), "instance": instance}))
}

/// `POST /control/shutdown`: a newer client replacing this hub asks it to exit gracefully.
/// Authorized by the control secret, which only the hub's own state dir holds.
async fn control_shutdown(headers: HeaderMap) -> Response {
    let bearer =
        headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "));
    if !bearer.is_some_and(crate::local_hub::control_matches) {
        return text(StatusCode::UNAUTHORIZED, "Unauthorized");
    }
    crate::local_hub::request_shutdown();
    json_response(StatusCode::OK, json!({"ok": true}))
}

async fn asset(Path(name): Path<String>) -> Response {
    match assets::asset(&name) {
        Some(bytes) => (
            StatusCode::OK,
            [
                (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
                (header::CONTENT_TYPE, HeaderValue::from_static("application/javascript; charset=utf-8")),
                (header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
            ],
            bytes,
        )
            .into_response(),
        None => text(StatusCode::NOT_FOUND, "Asset not found"),
    }
}

fn html(body: String, csp: String) -> Response {
    (
        StatusCode::OK,
        [
            (header::CACHE_CONTROL, "no-store".to_string()),
            (header::CONTENT_SECURITY_POLICY, csp),
            (header::CONTENT_TYPE, "text/html; charset=utf-8".to_string()),
            (header::REFERRER_POLICY, "no-referrer".to_string()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
            (header::X_FRAME_OPTIONS, "DENY".to_string()),
        ],
        body,
    )
        .into_response()
}

async fn page(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    if !state.hub.has(&id) {
        return text(StatusCode::NOT_FOUND, "Briefing not found");
    }
    let nonce = random_token(18);
    let csp = format!(
        "default-src 'none'; script-src 'self' 'nonce-{nonce}' 'unsafe-eval'; style-src 'self' 'unsafe-inline'; \
         connect-src 'self' http: https:; img-src 'self' data: http: https:; media-src 'self' http: https:; base-uri 'none'; form-action 'self'; frame-ancestors 'none'"
    );
    html(assets::render(assets::PAGE_HTML, &nonce), csp)
}

/// A file attached to a briefing. Fetched by `<img>` and `<video>`, which send no protocol header;
/// the briefing id is the capability, as for the page itself. Videos are fetched in byte ranges,
/// which Safari needs to play them at all.
async fn attachment(
    State(state): State<AppState>,
    Path((id, name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, HubError> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let path = state.hub.attachment(&id, &name).ok_or(HubError::NotFound)?;
    let mut file = tokio::fs::File::open(&path).await.map_err(|_| HubError::NotFound)?;
    let len = file.metadata().await.map_err(|_| HubError::NotFound)?.len();
    let mut head = Vec::with_capacity(attachments::SNIFF_BYTES);
    (&mut file).take(attachments::SNIFF_BYTES as u64).read_to_end(&mut head).await.map_err(|_| HubError::NotFound)?;
    let (media_type, _) = attachments::media_type(&head).ok_or(HubError::NotFound)?;
    let range =
        headers.get(header::RANGE).and_then(|value| value.to_str().ok()).and_then(|value| byte_range(value, len));
    let (status, start, end) = match range {
        None => (StatusCode::OK, 0, len),
        Some(Some((start, end))) => (StatusCode::PARTIAL_CONTENT, start, end),
        Some(None) => {
            let mut response = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            response.headers_mut().insert(header::CONTENT_RANGE, header_value(format!("bytes */{len}")));
            return Ok(response);
        }
    };
    file.seek(std::io::SeekFrom::Start(start)).await.map_err(|_| HubError::NotFound)?;
    let body = Body::from_stream(tokio_util::io::ReaderStream::new(file.take(end - start)));
    let mut response = (status, body).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(media_type));
    headers.insert(header::CONTENT_LENGTH, header_value((end - start).to_string()));
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if status == StatusCode::PARTIAL_CONTENT {
        headers.insert(header::CONTENT_RANGE, header_value(format!("bytes {start}-{}/{len}", end - 1)));
    }
    let cache = if state.config.strict_auth { "private, no-store" } else { "private, max-age=31536000, immutable" };
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("default-src 'none'"));
    Ok(response)
}

fn header_value(value: String) -> HeaderValue {
    HeaderValue::try_from(value).expect("digits and ASCII punctuation")
}

/// The half-open byte range a `Range` header asks for in a file of `len` bytes: `None` to send the
/// whole file (no single byte range asked), `Some(None)` when the range is outside the file.
fn byte_range(value: &str, len: u64) -> Option<Option<(u64, u64)>> {
    let (first, last) = value.strip_prefix("bytes=")?.split_once('-')?;
    let number = |text: &str| text.trim().parse::<u64>().ok();
    let range = match (first.trim().is_empty(), last.trim().is_empty()) {
        // The last `n` bytes.
        (true, false) => {
            let n = number(last)?.min(len);
            Some((len - n, len))
        }
        (false, true) => Some((number(first)?, len)),
        (false, false) => Some((number(first)?, number(last)?.saturating_add(1).min(len))),
        (true, true) => return None,
    };
    Some(range.filter(|(start, end)| start < end))
}

async fn dashboard() -> Response {
    let nonce = random_token(18);
    let csp = format!(
        "default-src 'none'; script-src 'nonce-{nonce}'; style-src 'unsafe-inline'; connect-src 'self'; \
         base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
    );
    html(assets::render(assets::DASHBOARD_HTML, &nonce), csp)
}

async fn presentation(State(state): State<AppState>, Path(id): Path<String>) -> Result<Response, HubError> {
    let payload = state.hub.page_payload(&id).ok_or(HubError::NotFound)?;
    Ok(json_response(StatusCode::OK, payload))
}

fn origin_ok(state: &AppState, headers: &HeaderMap) -> bool {
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|origin| state.config.origin_allowed(origin, host))
}

/// Agent mutations accept requests without an `Origin` (CLIs and agents send none) but refuse a
/// browser one from another site, so a page elsewhere cannot create or cancel briefings.
fn agent_origin_ok(state: &AppState, headers: &HeaderMap) -> bool {
    !headers.contains_key(header::ORIGIN) || origin_ok(state, headers)
}

async fn submit(state: AppState, headers: HeaderMap, id: String, body: Value, cancelled: bool) -> Response {
    if !origin_ok(&state, &headers) {
        return text(StatusCode::FORBIDDEN, "Forbidden");
    }
    match state.hub.submit(&id, &body, cancelled) {
        Ok(()) => json_response(StatusCode::OK, json!({"ok": true})),
        Err(error) => error.into_response(),
    }
}

async fn complete(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    submit(state, headers, id, body, false).await
}

async fn cancel_from_browser(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    submit(state, headers, id, body, true).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DraftRequest {
    /// Revision the browser last loaded or saved; omit to overwrite unconditionally.
    #[serde(default)]
    pub base_revision: Option<u64>,
    pub draft: Value,
}

/// `PUT /api/{id}/draft`: 200 `{revision}` when saved, 409 `{revision, draft}` when the
/// server has a newer draft than `baseRevision`.
async fn save_draft(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<DraftRequest>,
) -> Result<Response, HubError> {
    if !origin_ok(&state, &headers) {
        return Ok(text(StatusCode::FORBIDDEN, "Forbidden"));
    }
    if !body.draft.is_object() {
        return Ok(json_response(StatusCode::BAD_REQUEST, json!({"error": "draft must be an object"})));
    }
    Ok(match state.hub.save_draft(&id, body.base_revision, body.draft)? {
        DraftSave::Saved { revision } => json_response(StatusCode::OK, json!({"revision": revision})),
        DraftSave::Stale { revision, draft } => {
            json_response(StatusCode::CONFLICT, json!({"error": "stale", "revision": revision, "draft": draft}))
        }
    })
}

// ---- Agent API (hub mode) ----

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateRequest {
    pub presentation: Briefing,
    /// Who created it, e.g. `claude-code@laptop`; shown on the dashboard.
    #[serde(flatten)]
    pub origin: Origin,
}

/// The part of a multipart create that carries the [`CreateRequest`]. Every later part is an
/// attachment, named as the presentation refers to it.
pub const CREATE_PART: &str = "request";

/// Create a briefing from a JSON [`CreateRequest`], or from `multipart/form-data` when it brings
/// attachments: the request first, then each attachment, streamed to the hub's disk.
async fn agent_create(
    State(site): State<AppState>,
    Extension(Protocol(protocol)): Extension<Protocol>,
    request: Request<Body>,
) -> Response {
    if !agent_origin_ok(&site, request.headers()) {
        return text(StatusCode::FORBIDDEN, "Forbidden");
    }
    let multipart = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("multipart/form-data"));
    let received = if multipart {
        receive_attachments(&site, request).await.map(|(body, staged)| (body, Some(staged)))
    } else {
        receive_json(request.into_body()).await.map(|body| (body, None))
    };
    let (body, staged) = match received {
        Ok(received) => received,
        Err(response) => return *response,
    };
    match site.create(body.presentation, staged, body.origin).await {
        Ok(created) => {
            let mut created = serde_json::to_value(created).unwrap_or_default();
            if protocol == 2 {
                protocol::created_to_v2(&mut created);
            }
            json_response(StatusCode::CREATED, created)
        }
        Err(error) if error.is::<content::ValidationError>() => bad_request(error.to_string()),
        Err(error) => json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": error.to_string()})),
    }
}

fn bad_request(error: impl std::fmt::Display) -> Response {
    json_response(StatusCode::BAD_REQUEST, json!({"error": error.to_string()}))
}

async fn receive_json(body: Body) -> Result<CreateRequest, Box<Response>> {
    let bytes = axum::body::to_bytes(body, MAX_AGENT_REQUEST_BYTES)
        .await
        .map_err(|_| Box::new(text(StatusCode::PAYLOAD_TOO_LARGE, "Request too large")))?;
    Ok(serde_json::from_slice(&bytes).map_err(bad_request)?)
}

/// The request part, then each attachment written to a staging place on the hub's disk, within
/// the hub's total.
async fn receive_attachments(
    site: &Site,
    request: Request<Body>,
) -> Result<(CreateRequest, crate::store::Staged), Box<Response>> {
    use axum::extract::{FromRequest, Multipart};
    use tokio::io::AsyncWriteExt;
    let mut multipart = Multipart::from_request(request, &()).await.map_err(IntoResponse::into_response)?;
    let bad_part = |error: axum::extract::multipart::MultipartError| bad_request(error.body_text());
    // Each part must be dropped before the next is asked for.
    let json = {
        let mut field = multipart.next_field().await.map_err(bad_part)?.filter(|f| f.name() == Some(CREATE_PART));
        let Some(field) = field.as_mut() else {
            return Err(bad_request(format!("a multipart create starts with its `{CREATE_PART}` part")).into());
        };
        let mut json = Vec::new();
        while let Some(chunk) = field.chunk().await.map_err(bad_part)? {
            json.extend_from_slice(&chunk);
            if json.len() > MAX_AGENT_REQUEST_BYTES {
                return Err(text(StatusCode::PAYLOAD_TOO_LARGE, "Request too large").into());
            }
        }
        json
    };
    let body: CreateRequest = serde_json::from_slice(&json).map_err(bad_request)?;
    // Before taking what may be gigabytes for it.
    content::validate(&body.presentation).map_err(bad_request)?;
    let mut staged = site.hub.stage().map_err(IntoResponse::into_response)?;
    let over_quota = || {
        json_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({"error": format!("the hub keeps at most {}GB of attachments; this briefing's would go over", MAX_HUB_BYTES / 1024 / 1024 / 1024)}),
        )
    };
    // Measured again as it grows, since other uploads share the total.
    const REMEASURE_EVERY: u64 = 64 * 1024 * 1024;
    let mut used = site.hub.attachment_bytes();
    while let Some(mut field) = multipart.next_field().await.map_err(bad_part)? {
        let name = field.name().unwrap_or_default().to_owned();
        if staged.attachments.len() == MAX_ATTACHMENTS {
            return Err(bad_request(format!("a briefing can attach at most {MAX_ATTACHMENTS} files")).into());
        }
        let path = staged
            .path(&name)
            .filter(|_| staged.attachments.iter().all(|(seen, _)| *seen != name))
            .ok_or_else(|| bad_request(format!("attachment name {name:?} is invalid or repeated")))?;
        let storage = |error: std::io::Error| HubError::Storage(error.to_string()).into_response();
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&path).await.map_err(storage)?;
        let mut head = Vec::with_capacity(attachments::SNIFF_BYTES);
        let mut unmeasured = 0;
        while let Some(chunk) = field.chunk().await.map_err(bad_part)? {
            let wanted = attachments::SNIFF_BYTES.saturating_sub(head.len()).min(chunk.len());
            head.extend_from_slice(&chunk[..wanted]);
            used += chunk.len() as u64;
            unmeasured += chunk.len() as u64;
            if unmeasured >= REMEASURE_EVERY {
                used = site.hub.attachment_bytes() + chunk.len() as u64;
                unmeasured = 0;
            }
            if used > MAX_HUB_BYTES {
                return Err(over_quota().into());
            }
            file.write_all(&chunk).await.map_err(storage)?;
        }
        file.sync_all().await.map_err(storage)?;
        let Some((_, kind)) = attachments::media_type(&head) else {
            return Err(bad_request(format!("attachment {name} is not {}", attachments::KINDS)).into());
        };
        staged.attachments.push((name, kind));
    }
    Ok((body, staged))
}

async fn agent_list(State(site): State<AppState>, Extension(Protocol(protocol)): Extension<Protocol>) -> Response {
    let mut briefings = serde_json::to_value(site.list()).unwrap_or_default();
    if protocol == 2 {
        briefings.as_array_mut().into_iter().flatten().for_each(protocol::info_to_v2);
    }
    json_response(StatusCode::OK, json!({"briefings": briefings}))
}

async fn agent_info(
    State(site): State<AppState>,
    Extension(Protocol(protocol)): Extension<Protocol>,
    Path(id): Path<String>,
) -> Result<Response, HubError> {
    let mut info = serde_json::to_value(site.info(&id).ok_or(HubError::NotFound)?).unwrap_or_default();
    if protocol == 2 {
        protocol::info_to_v2(&mut info);
    }
    Ok(json_response(StatusCode::OK, info))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WaitQuery {
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

pub fn clamp_wait(requested: Option<u64>) -> Duration {
    requested.map(Duration::from_secs).unwrap_or(DEFAULT_WAIT).min(MAX_WAIT)
}

/// `GET /agent/briefings/{id}/wait`: a [`BriefingOutcome`], `pending` once the timeout passes.
async fn agent_wait(
    State(site): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<WaitQuery>,
    device: Option<axum::Extension<crate::auth_http::AuthenticatedDevice>>,
) -> Result<Response, HubError> {
    let wait_dur = clamp_wait(query.timeout_secs);
    let outcome = if let (Some(auth), Some(axum::Extension(dev))) = (&site.auth, device) {
        let mut rx = auth.subscribe_revocations();
        let wait_fut = site.hub.wait(&id, wait_dur);
        tokio::pin!(wait_fut);
        loop {
            tokio::select! {
                res = &mut wait_fut => break res?,
                changed = rx.changed() => {
                    if changed.is_err() || !auth.is_device_active(&dev.0) {
                        return Ok(json_response(
                            StatusCode::UNAUTHORIZED,
                            json!({"error": "client certificate revoked"}),
                        ));
                    }
                }
            }
        }
    } else {
        site.hub.wait(&id, wait_dur).await?
    };
    let body = serde_json::to_value(BriefingOutcome { briefing_id: id, outcome }).unwrap_or_default();
    Ok(json_response(StatusCode::OK, body))
}

async fn agent_cancel(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, HubError> {
    if !agent_origin_ok(&state, &headers) {
        return Ok(text(StatusCode::FORBIDDEN, "Forbidden"));
    }
    state.hub.status(&id).ok_or(HubError::NotFound)?;
    Ok(json_response(StatusCode::OK, json!({"ok": true, "cancelled": state.hub.cancel(&id)?})))
}

/// Build the router. `mcp` is an optional router (e.g. one that nests an MCP service at
/// `/mcp`).
pub fn router(site: Arc<Site>, mcp: Option<Router<Arc<Site>>>) -> Router {
    let state = site;
    // Fetched without a protocol header: by browsers, by MCP clients, and by clients finding
    // or replacing a hub of any version. So these stay outside the protocol negotiation.
    let mut unversioned = Router::new()
        .route("/healthz", get(healthz))
        .route(&format!("{}{{name}}", assets::ASSET_PREFIX), get(asset))
        .route("/briefing/{id}", get(page))
        .route("/briefing/{id}/images/{name}", get(attachment))
        .route("/", get(dashboard))
        .route("/control/shutdown", post(control_shutdown));
    if let Some(mcp) = mcp {
        unversioned = unversioned.merge(mcp.layer(DefaultBodyLimit::max(MAX_AGENT_REQUEST_BYTES)));
    }
    let page_api = Router::new()
        .route("/api/briefings", get(agent_list))
        .route("/api/briefings/{id}/cancel", post(agent_cancel))
        .route("/api/{id}/presentation", get(presentation))
        .route("/api/{id}/draft", axum::routing::put(save_draft))
        .route("/api/{id}/complete", post(complete))
        .route("/api/{id}/cancel", post(cancel_from_browser))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES));
    let agent_api = Router::new()
        .route(
            "/agent/briefings",
            // Attachments are limited by the hub's total instead, as they arrive.
            post(agent_create).layer(DefaultBodyLimit::disable()).get(agent_list),
        )
        .route("/agent/briefings/{id}", get(agent_info))
        .route("/agent/briefings/{id}/wait", get(agent_wait))
        .route("/agent/briefings/{id}/cancel", post(agent_cancel))
        .layer(DefaultBodyLimit::max(MAX_AGENT_REQUEST_BYTES));
    let versioned = page_api.merge(agent_api).layer(middleware::from_fn(protocol_layer));
    unversioned.merge(versioned).layer(middleware::from_fn_with_state(state.clone(), check_host)).with_state(state)
}

/// Browser-only HTTPS router for authenticated mode (passkey + session cookie).
/// Never serves `/agent/*`, `/control/shutdown`, or `/mcp`.
pub fn browser_router(site: Arc<Site>, auth: Arc<crate::auth::AuthRuntime>) -> Router {
    let protected_unversioned = Router::new()
        .route(&format!("{}{{name}}", assets::ASSET_PREFIX), get(asset))
        .route("/briefing/{id}", get(page))
        .route("/briefing/{id}/images/{name}", get(attachment))
        .route("/", get(dashboard));
    let protected_api = Router::new()
        .route("/api/briefings", get(agent_list))
        .route("/api/briefings/{id}/cancel", post(agent_cancel))
        .route("/api/{id}/presentation", get(presentation))
        .route("/api/{id}/draft", axum::routing::put(save_draft))
        .route("/api/{id}/complete", post(complete))
        .route("/api/{id}/cancel", post(cancel_from_browser))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .route_layer(middleware::from_fn(protocol_layer));
    let protected = protected_unversioned
        .merge(protected_api)
        .with_state(site.clone())
        .layer(middleware::from_fn_with_state(auth.clone(), crate::auth_http::require_browser_session));
    let public = Router::new().route("/healthz", get(healthz)).merge(crate::auth_http::auth_routes(auth));
    public.merge(protected).layer(middleware::from_fn_with_state(site, check_host))
}

/// Agent-only mTLS HTTPS router for authenticated mode (`/agent/briefings` family only).
/// Never serves browser pages, dashboard, passkey routes, `/control/shutdown`, or `/mcp`.
pub fn agent_router(site: Arc<Site>, auth: Arc<crate::auth::AuthRuntime>) -> Router {
    let agent_api = Router::new()
        .route("/agent/briefings", post(agent_create).layer(DefaultBodyLimit::disable()).get(agent_list))
        .route("/agent/briefings/{id}", get(agent_info))
        .route("/agent/briefings/{id}/wait", get(agent_wait))
        .route("/agent/briefings/{id}/cancel", post(agent_cancel))
        .layer(DefaultBodyLimit::max(MAX_AGENT_REQUEST_BYTES))
        .layer(middleware::from_fn(protocol_layer))
        .with_state(site.clone())
        .layer(middleware::from_fn_with_state(auth, crate::auth_http::require_agent_device));
    agent_api.layer(middleware::from_fn_with_state(site, check_host))
}

pub struct RunningServer {
    pub local_addr: SocketAddr,
    /// Address reachable by clients on this machine, even without a host tailnet interface.
    pub client_addr: SocketAddr,
    pub shutdown: CancellationToken,
    pub task: tokio::task::JoinHandle<()>,
    pub(crate) background: Vec<tokio::task::JoinHandle<()>>,
}

impl RunningServer {
    pub(crate) fn with_background_task(mut self, task: tokio::task::JoinHandle<()>) -> Self {
        self.background.push(task);
        self
    }

    pub async fn stop(self) {
        self.shutdown.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), self.task).await;
        for task in self.background {
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        }
    }
}

/// Bind `host:port` (port 0 = ephemeral). Serve it with [`serve_listener`].
pub async fn bind(host: IpAddr, port: u16) -> std::io::Result<tokio::net::TcpListener> {
    tokio::net::TcpListener::bind((host, port)).await
}

/// Serve `router` on an already-bound listener until the returned token is cancelled.
pub fn serve_listener(
    router: Router,
    listener: impl axum::serve::Listener<Addr = SocketAddr>,
) -> std::io::Result<RunningServer> {
    let local_addr = listener.local_addr()?;
    let shutdown = CancellationToken::new();
    let task = serve_task(router, listener, shutdown.clone());
    Ok(RunningServer { local_addr, client_addr: local_addr, shutdown, task, background: Vec::new() })
}

pub(crate) fn serve_task(
    router: Router,
    listener: impl axum::serve::Listener<Addr = SocketAddr>,
    signal: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let server = axum::serve(listener, router).with_graceful_shutdown(async move { signal.cancelled().await });
        if let Err(error) = server.await {
            tracing::error!(%error, "briefing http server stopped");
        }
    })
}

pub fn origin_for(public_host: IpAddr, port: u16) -> String {
    format!("http://{}:{port}", canonical_host(public_host))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_ranges_are_clamped_to_the_file() {
        assert_eq!(byte_range("bytes=0-", 10), Some(Some((0, 10))));
        assert_eq!(byte_range("bytes=2-4", 10), Some(Some((2, 5))));
        assert_eq!(byte_range("bytes=5-99", 10), Some(Some((5, 10))));
        assert_eq!(byte_range("bytes=-3", 10), Some(Some((7, 10))));
        assert_eq!(byte_range("bytes=10-", 10), Some(None));
        assert_eq!(byte_range("bytes=0-1,4-5", 10), None, "several ranges get the whole file");
        assert_eq!(byte_range("items=0-1", 10), None);
    }

    fn config() -> HttpConfig {
        HttpConfig {
            public_origin: "http://127.0.0.1:4000".into(),
            allowed: vec![("127.0.0.1".into(), None), ("briefings.example".into(), None)],
            strict_auth: false,
        }
    }

    #[test]
    fn host_and_origin_checks() {
        let config = config();
        assert!(config.host_allowed("127.0.0.1:4000"));
        assert!(config.host_allowed("127.0.0.1"));
        assert!(config.host_allowed("Briefings.Example"));
        assert!(!config.host_allowed("localhost:4000"));
        assert!(!config.host_allowed("evil.example:4000"));
        assert!(!config.host_allowed(""));
        // One port grammar for every host spelling, bracketed or not.
        assert!(!config.host_allowed("127.0.0.1:"));
        assert!(!config.host_allowed("127.0.0.1:99999"));
        assert!(!config.host_allowed("127.0.0.1:+80"));
        let host = Some("127.0.0.1:4000");
        assert!(config.origin_allowed("http://127.0.0.1:4000", host));
        assert!(config.origin_allowed("http://127.0.0.1:4000", None), "the public origin needs no Host");
        assert!(!config.origin_allowed("null", host));
        assert!(!config.origin_allowed("http://attacker.example", host));
        // Same host, another port or scheme: another site.
        assert!(!config.origin_allowed("http://127.0.0.1:3000", host));
        assert!(!config.origin_allowed("https://127.0.0.1:4000", host));
        // Behind a proxy: the public origin exactly, or the bound address on the port reached.
        let proxied = HttpConfig::new("https://briefings.example".into(), "127.0.0.1".parse().unwrap());
        assert!(proxied.origin_allowed("https://briefings.example", Some("briefings.example")));
        assert!(!proxied.origin_allowed("http://briefings.example", Some("briefings.example")));
        assert!(!proxied.origin_allowed("https://briefings.example:8443", Some("briefings.example")));
        assert!(proxied.origin_allowed("http://127.0.0.1:7789", Some("127.0.0.1:7789")));
        assert!(!proxied.origin_allowed("http://127.0.0.1:3000", Some("127.0.0.1:7789")));
        assert!(!proxied.origin_allowed("http://127.0.0.1:7789", None));
        assert_eq!(config.briefing_url("abc"), "http://127.0.0.1:4000/briefing/abc");
        assert_eq!(origin_for("fd7a::1".parse().unwrap(), 8), "http://[fd7a::1]:8");
        assert_eq!(clamp_wait(Some(10_000)), MAX_WAIT);
        assert_eq!(clamp_wait(None), DEFAULT_WAIT);
    }

    #[test]
    fn ipv6_bind_hosts_and_origins_use_brackets() {
        for origin in ["http://[::1]:4000", "https://briefings.example"] {
            let config = HttpConfig::new(origin.into(), "::1".parse().unwrap());
            assert!(config.allowed_hosts().contains(&"[::1]".to_string()));
            assert!(config.host_allowed("[::1]"));
            assert!(config.host_allowed("[::1]:4000"));
            let host = Some("[::1]:4000");
            assert!(config.origin_allowed("http://[::1]:4000", host));
            assert!(!config.host_allowed("::1"));
            assert!(!config.host_allowed("[::2]:4000"));
            assert!(!config.origin_allowed("http://[::2]:4000", host));
            assert!(!config.host_allowed("[::1].evil.example:4000"));
            assert!(!config.origin_allowed("http://[::1].evil.example:4000", host));
        }
        let mapped = HttpConfig::new("https://briefings.example".into(), "::ffff:127.0.0.1".parse().unwrap());
        for host in ["[::ffff:127.0.0.1]:4000", "[0:0:0:0:0:ffff:7f00:1]:4000", "[::ffff:7f00:1]"] {
            assert!(mapped.host_allowed(host), "{host}");
        }
        for host in [
            "[::ffff:127.0.0.2]:4000",
            "[::ffff:127.0.0.1].evil:4000",
            "[::ffff:127.0.0.1]:",
            "[::ffff:127.0.0.1]:65536",
            "[::ffff:127.0.0.1]:+80",
            "[::ffff:127.0.0.1]@evil",
            "[::ffff:127.0.0.1%lo]:4000",
        ] {
            assert!(!mapped.host_allowed(host), "{host}");
        }
        assert_eq!(origin_for("::ffff:127.0.0.1".parse().unwrap(), 4000), "http://[::ffff:7f00:1]:4000");
        assert_eq!(origin_for("::1".parse().unwrap(), 4000), "http://[::1]:4000");
        let proxied = HttpConfig::new("http://[::1]:4000".into(), "127.0.0.1".parse().unwrap());
        assert_eq!(proxied.allowed_hosts(), vec!["127.0.0.1".to_string(), "[::1]:4000".to_string()]);
        assert!(proxied.host_allowed("[::1]:4000") && !proxied.host_allowed("[::1]:4001"));
    }

    #[test]
    fn allowed_hosts_follow_the_public_origin() {
        let plain = HttpConfig::new("http://127.0.0.1:4000".into(), "127.0.0.1".parse().unwrap());
        assert_eq!(plain.allowed_hosts(), vec!["127.0.0.1".to_string()]);
        let proxied = HttpConfig::new("https://briefings.example".into(), "100.64.0.1".parse().unwrap());
        assert_eq!(proxied.allowed_hosts(), vec!["100.64.0.1".to_string(), "briefings.example".to_string()]);
        assert!(proxied.host_allowed("briefings.example"));
        assert!(proxied.origin_allowed("https://briefings.example", Some("briefings.example")));
    }
}
