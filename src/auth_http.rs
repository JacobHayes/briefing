//! TLS listener, WebAuthn browser auth routes, and mTLS agent middleware for the authenticated hub.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::connect_info::Connected;
use axum::extract::{ConnectInfo, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::serve::{IncomingStream, Listener};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::Rng;
use rustls::ServerConfig;
use serde::Deserialize;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;
use webauthn_rs::prelude::{PublicKeyCredential, RegisterPublicKeyCredential};

use crate::auth::{AuthRuntime, SESSION_COOKIE_NAME, SESSION_INACTIVE_TTL, fingerprint_der};

const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Peer metadata attached to every TLS connection via Axum `ConnectInfo<TlsPeer>`.
#[derive(Debug, Clone)]
pub struct TlsPeer {
    pub addr: SocketAddr,
    pub client_fingerprint: Option<String>,
}

/// Verified device certificate fingerprint inserted into agent request extensions.
#[derive(Debug, Clone)]
pub struct AuthenticatedDevice(pub String);

/// An `axum::serve::Listener` that terminates TLS per-connection in spawned tasks so a single
/// stalled handshake cannot block other clients.
pub struct TlsListener {
    local_addr: SocketAddr,
    rx: mpsc::Receiver<(TlsStream<tokio::net::TcpStream>, TlsPeer)>,
    accept_task: tokio::task::JoinHandle<()>,
}

impl Drop for TlsListener {
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

impl TlsListener {
    pub fn new(tcp: TcpListener, tls_config: Arc<ServerConfig>) -> std::io::Result<Self> {
        let local_addr = tcp.local_addr()?;
        let acceptor = TlsAcceptor::from(tls_config);
        let (tx, rx) = mpsc::channel(64);
        let accept_task = tokio::spawn(async move {
            loop {
                let (stream, addr) = match tcp.accept().await {
                    Ok(pair) => pair,
                    Err(error) => {
                        tracing::warn!(%error, "TLS TCP accept failed");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };
                let acceptor = acceptor.clone();
                let tx = tx.clone();
                tokio::spawn(async move {
                    let accepted = tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await;
                    let Ok(Ok(tls_stream)) = accepted else {
                        return;
                    };
                    let client_fingerprint = tls_stream
                        .get_ref()
                        .1
                        .peer_certificates()
                        .and_then(|certs| certs.first())
                        .map(|cert| fingerprint_der(cert.as_ref()));
                    let peer = TlsPeer { addr, client_fingerprint };
                    let _ = tx.send((tls_stream, peer)).await;
                });
            }
        });
        Ok(Self { local_addr, rx, accept_task })
    }
}

impl Listener for TlsListener {
    type Io = TlsStream<tokio::net::TcpStream>;
    type Addr = TlsPeer;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.rx.recv().await {
            Some(pair) => pair,
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        Ok(TlsPeer { addr: self.local_addr, client_fingerprint: None })
    }
}

impl Connected<IncomingStream<'_, TlsListener>> for TlsPeer {
    fn connect_info(stream: IncomingStream<'_, TlsListener>) -> Self {
        stream.remote_addr().clone()
    }
}

/// Extract the `__Host-briefing_session` cookie value from request headers.
pub fn session_cookie(headers: &HeaderMap) -> Option<String> {
    for raw in headers.get_all(header::COOKIE) {
        let Ok(text) = raw.to_str() else { continue };
        for part in text.split(';') {
            let Some((name, value)) = part.trim().split_once('=') else { continue };
            if name.trim() == SESSION_COOKIE_NAME {
                let val = value.trim();
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

fn set_session_cookie(token: &str) -> HeaderValue {
    HeaderValue::try_from(format!(
        "{SESSION_COOKIE_NAME}={token}; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age={SESSION_INACTIVE_TTL}"
    ))
    .expect("ASCII cookie value")
}

fn clear_session_cookie() -> HeaderValue {
    HeaderValue::from_static("__Host-briefing_session=; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age=0")
}

/// Validate a `?next=` redirect target: must be a relative same-origin path starting with `/`
/// and not `//`.
pub fn safe_next(next: Option<&str>) -> String {
    match next {
        Some(path)
            if path.starts_with('/') && !path.starts_with("//") && !path.contains('\r') && !path.contains('\n') =>
        {
            path.to_string()
        }
        _ => "/".to_string(),
    }
}

/// Middleware protecting browser routes (dashboard, pages, API, attachments, assets).
pub async fn require_browser_session(State(auth): State<Arc<AuthRuntime>>, request: Request, next: Next) -> Response {
    if let Some(token) = session_cookie(request.headers())
        && auth.validate_session(&token)
    {
        return next.run(request).await;
    }
    let path = request.uri().path();
    let is_html_nav = request.method() == axum::http::Method::GET
        && (path == "/" || (path.starts_with("/briefing/") && !path.contains("/images/")));
    if is_html_nav {
        let target = request.uri().path_and_query().map(|pq| pq.as_str()).unwrap_or("/");
        let encoded = url::form_urlencoded::byte_serialize(target.as_bytes()).collect::<String>();
        let dest = if auth.has_passkeys() {
            format!("/auth/login?next={encoded}")
        } else {
            format!("/auth/register?next={encoded}")
        };
        return Redirect::to(&dest).into_response();
    }
    (
        StatusCode::UNAUTHORIZED,
        [
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            (header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
        ],
        Json(json!({"error": "authentication required"})),
    )
        .into_response()
}

/// Middleware protecting the mTLS agent listener: requires a verified, currently active device
/// certificate fingerprint on every request (even over pooled connections).
pub async fn require_agent_device(
    State(auth): State<Arc<AuthRuntime>>,
    ConnectInfo(peer): ConnectInfo<TlsPeer>,
    mut request: Request,
    next: Next,
) -> Response {
    let Some(fp) = peer.client_fingerprint else {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(json!({"error": "client certificate required"})),
        )
            .into_response();
    };
    if !auth.is_device_active(&fp) {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(json!({"error": "client certificate revoked or not approved"})),
        )
            .into_response();
    }
    request.extensions_mut().insert(AuthenticatedDevice(fp));
    next.run(request).await
}

#[derive(Deserialize)]
struct NextQuery {
    next: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegisterStartBody {
    pairing_code: Option<String>,
    #[serde(default)]
    label: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegisterFinishBody {
    challenge_id: String,
    pairing_code: Option<String>,
    credential: RegisterPublicKeyCredential,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoginFinishBody {
    challenge_id: String,
    credential: PublicKeyCredential,
}

fn auth_origin_ok(auth: &AuthRuntime, headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    origin.trim().eq_ignore_ascii_case(&auth.browser_origin)
}

/// Public browser authentication routes mounted on the browser HTTPS listener.
pub fn auth_routes(auth: Arc<AuthRuntime>) -> Router {
    Router::new()
        .route("/auth/login", get(login_page))
        .route("/auth/register", get(register_page))
        .route("/auth/login/start", post(login_start))
        .route("/auth/login/finish", post(login_finish))
        .route("/auth/register/start", post(register_start))
        .route("/auth/register/finish", post(register_finish))
        .route("/auth/logout", post(logout))
        .with_state(auth)
}

fn nonce() -> String {
    let mut bytes = [0u8; 18];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn html_page(body: String, nonce_val: &str) -> Response {
    let csp = format!(
        "default-src 'none'; script-src 'nonce-{nonce_val}'; style-src 'nonce-{nonce_val}'; connect-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'"
    );
    (
        StatusCode::OK,
        [
            (header::CONTENT_SECURITY_POLICY, HeaderValue::try_from(csp).expect("ASCII CSP")),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            (header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
            (header::REFERRER_POLICY, HeaderValue::from_static("no-referrer")),
        ],
        Html(body),
    )
        .into_response()
}

async fn login_page(State(auth): State<Arc<AuthRuntime>>, Query(q): Query<NextQuery>, headers: HeaderMap) -> Response {
    let next = safe_next(q.next.as_deref());
    if let Some(token) = session_cookie(&headers)
        && auth.validate_session(&token)
    {
        return Redirect::to(&next).into_response();
    }
    let n = nonce();
    let next_json = serde_json::to_string(&next).unwrap_or_else(|_| "\"/\"".into());
    let has_passkeys = auth.has_passkeys();
    let html = format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<meta name="color-scheme" content="light dark">
<title>Sign in — Briefing</title>
<style nonce="{n}">
  :root {{ color-scheme: light dark; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif; }}
  body {{ margin: 0; min-height: 100vh; display: grid; place-items: center; background: Canvas; color: CanvasText; }}
  main {{ width: min(380px, 92vw); padding: 2rem; border: 1px solid color-mix(in srgb, CanvasText 16%, transparent); border-radius: 12px; }}
  h1 {{ margin: 0 0 0.5rem; font-size: 1.35rem; }}
  p {{ margin: 0 0 1.25rem; opacity: 0.8; line-height: 1.45; font-size: 0.95rem; }}
  button {{ width: 100%; padding: 0.75rem 1rem; border-radius: 8px; border: 0; font-size: 1rem; font-weight: 600; cursor: pointer; background: LinkText; color: Canvas; }}
  button:disabled {{ opacity: 0.6; cursor: wait; }}
  .err {{ margin-top: 1rem; color: #c62828; font-size: 0.9rem; min-height: 1.2em; }}
  .alt {{ margin-top: 1.25rem; font-size: 0.88rem; opacity: 0.8; }}
  a {{ color: LinkText; }}
</style>
</head>
<body>
<main>
  <h1>Sign in to Briefing</h1>
  <p>Authenticate with your passkey to view briefings and submit feedback.</p>
  <button id="go" type="button">Sign in with Passkey</button>
  <div id="err" class="err" role="alert"></div>
  <div class="alt">Need to enroll a passkey? <a id="reg" href="/auth/register">Register with a pairing code</a></div>
</main>
<script nonce="{n}">
const NEXT = {next_json};
const HAS_PASSKEYS = {has_passkeys};
document.getElementById("reg").href = "/auth/register?next=" + encodeURIComponent(NEXT);
const b64uToBuf = s => {{
  const pad = "=".repeat((4 - s.length % 4) % 4);
  const bin = atob((s + pad).replace(/-/g, "+").replace(/_/g, "/"));
  return Uint8Array.from(bin, c => c.charCodeAt(0)).buffer;
}};
const bufToB64u = buf => {{
  const bytes = new Uint8Array(buf);
  let bin = "";
  for (const b of bytes) bin += String.fromCharCode(b);
  return btoa(bin).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}};
const btn = document.getElementById("go");
const err = document.getElementById("err");
if (!HAS_PASSKEYS) {{
  err.textContent = "No passkeys registered yet. Run `briefing auth pair` on the hub and register one.";
}}
btn.addEventListener("click", async () => {{
  err.textContent = "";
  btn.disabled = true;
  try {{
    const r1 = await fetch("/auth/login/start", {{ method: "POST", headers: {{ "content-type": "application/json" }}, body: "{{}}" }});
    const d1 = await r1.json();
    if (!r1.ok) throw new Error(d1.error || ("HTTP " + r1.status));
    const pub = d1.publicKey;
    pub.challenge = b64uToBuf(pub.challenge);
    if (pub.allowCredentials) {{
      pub.allowCredentials = pub.allowCredentials.map(c => ({{ ...c, id: b64uToBuf(c.id) }}));
    }}
    const cred = await navigator.credentials.get({{ publicKey: pub }});
    const payload = {{
      challengeId: d1.challengeId,
      credential: {{
        id: cred.id,
        rawId: bufToB64u(cred.rawId),
        type: cred.type,
        response: {{
          authenticatorData: bufToB64u(cred.response.authenticatorData),
          clientDataJSON: bufToB64u(cred.response.clientDataJSON),
          signature: bufToB64u(cred.response.signature),
          userHandle: cred.response.userHandle ? bufToB64u(cred.response.userHandle) : null,
        }},
        extensions: cred.getClientExtensionResults ? cred.getClientExtensionResults() : {{}},
      }},
    }};
    const r2 = await fetch("/auth/login/finish", {{ method: "POST", headers: {{ "content-type": "application/json" }}, body: JSON.stringify(payload) }});
    const d2 = await r2.json();
    if (!r2.ok) throw new Error(d2.error || ("HTTP " + r2.status));
    location.replace(NEXT);
  }} catch (e) {{
    err.textContent = e && e.message ? e.message : String(e);
    btn.disabled = false;
  }}
}});
</script>
</body>
</html>"#
    );
    html_page(html, &n)
}

async fn register_page(
    State(auth): State<Arc<AuthRuntime>>,
    Query(q): Query<NextQuery>,
    headers: HeaderMap,
) -> Response {
    let next = safe_next(q.next.as_deref());
    let has_session = session_cookie(&headers).is_some_and(|t| auth.validate_session(&t));
    let n = nonce();
    let next_json = serde_json::to_string(&next).unwrap_or_else(|_| "\"/\"".into());
    let html = format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<meta name="color-scheme" content="light dark">
<title>Register Passkey — Briefing</title>
<style nonce="{n}">
  :root {{ color-scheme: light dark; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif; }}
  body {{ margin: 0; min-height: 100vh; display: grid; place-items: center; background: Canvas; color: CanvasText; }}
  main {{ width: min(400px, 92vw); padding: 2rem; border: 1px solid color-mix(in srgb, CanvasText 16%, transparent); border-radius: 12px; }}
  h1 {{ margin: 0 0 0.5rem; font-size: 1.35rem; }}
  p {{ margin: 0 0 1.25rem; opacity: 0.8; line-height: 1.45; font-size: 0.95rem; }}
  label {{ display: block; font-size: 0.88rem; margin-bottom: 0.35rem; font-weight: 600; }}
  input {{ width: 100%; box-sizing: border-box; padding: 0.65rem 0.75rem; margin-bottom: 1rem; border-radius: 8px; border: 1px solid color-mix(in srgb, CanvasText 25%, transparent); background: Field; color: FieldText; font-size: 1rem; }}
  button {{ width: 100%; padding: 0.75rem 1rem; border-radius: 8px; border: 0; font-size: 1rem; font-weight: 600; cursor: pointer; background: LinkText; color: Canvas; }}
  button:disabled {{ opacity: 0.6; cursor: wait; }}
  .err {{ margin-top: 1rem; color: #c62828; font-size: 0.9rem; min-height: 1.2em; }}
  .alt {{ margin-top: 1.25rem; font-size: 0.88rem; opacity: 0.8; }}
  a {{ color: LinkText; }}
</style>
</head>
<body>
<main>
  <h1>Register a Passkey</h1>
  <p>{intro}</p>
  <form id="f">
    {code_field}
    <label for="label">Device label (optional)</label>
    <input id="label" name="label" type="text" placeholder="MacBook Touch ID" autocomplete="off">
    <button id="go" type="submit">Create Passkey</button>
  </form>
  <div id="err" class="err" role="alert"></div>
  <div class="alt"><a id="login" href="/auth/login">Back to sign in</a></div>
</main>
<script nonce="{n}">
const NEXT = {next_json};
document.getElementById("login").href = "/auth/login?next=" + encodeURIComponent(NEXT);
const b64uToBuf = s => {{
  const pad = "=".repeat((4 - s.length % 4) % 4);
  const bin = atob((s + pad).replace(/-/g, "+").replace(/_/g, "/"));
  return Uint8Array.from(bin, c => c.charCodeAt(0)).buffer;
}};
const bufToB64u = buf => {{
  const bytes = new Uint8Array(buf);
  let bin = "";
  for (const b of bytes) bin += String.fromCharCode(b);
  return btoa(bin).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}};
const form = document.getElementById("f");
const btn = document.getElementById("go");
const err = document.getElementById("err");
form.addEventListener("submit", async ev => {{
  ev.preventDefault();
  err.textContent = "";
  btn.disabled = true;
  try {{
    const codeInput = document.getElementById("code");
    const pairingCode = codeInput ? codeInput.value.trim() : null;
    const label = document.getElementById("label").value.trim();
    const r1 = await fetch("/auth/register/start", {{
      method: "POST",
      headers: {{ "content-type": "application/json" }},
      body: JSON.stringify({{ pairingCode, label }}),
    }});
    const d1 = await r1.json();
    if (!r1.ok) throw new Error(d1.error || ("HTTP " + r1.status));
    const pub = d1.publicKey;
    pub.challenge = b64uToBuf(pub.challenge);
    pub.user.id = b64uToBuf(pub.user.id);
    if (pub.excludeCredentials) {{
      pub.excludeCredentials = pub.excludeCredentials.map(c => ({{ ...c, id: b64uToBuf(c.id) }}));
    }}
    const cred = await navigator.credentials.create({{ publicKey: pub }});
    const payload = {{
      challengeId: d1.challengeId,
      pairingCode,
      credential: {{
        id: cred.id,
        rawId: bufToB64u(cred.rawId),
        type: cred.type,
        response: {{
          attestationObject: bufToB64u(cred.response.attestationObject),
          clientDataJSON: bufToB64u(cred.response.clientDataJSON),
          transports: cred.response.getTransports ? cred.response.getTransports() : undefined,
        }},
        extensions: cred.getClientExtensionResults ? cred.getClientExtensionResults() : {{}},
      }},
    }};
    const r2 = await fetch("/auth/register/finish", {{
      method: "POST",
      headers: {{ "content-type": "application/json" }},
      body: JSON.stringify(payload),
    }});
    const d2 = await r2.json();
    if (!r2.ok) throw new Error(d2.error || ("HTTP " + r2.status));
    location.replace(NEXT);
  }} catch (e) {{
    err.textContent = e && e.message ? e.message : String(e);
    btn.disabled = false;
  }}
}});
</script>
</body>
</html>"#,
        intro = if has_session {
            "You are already signed in. Add a backup passkey for this hub."
        } else {
            "Run <code>briefing auth pair</code> on the hub over SSH and enter the one-time pairing code below."
        },
        code_field = if has_session {
            ""
        } else {
            r#"<label for="code">Pairing code</label><input id="code" name="code" type="text" placeholder="XXXX-XXXX-XXXX" required autocomplete="one-time-code">"#
        }
    );
    html_page(html, &n)
}

async fn register_start(
    State(auth): State<Arc<AuthRuntime>>,
    headers: HeaderMap,
    Json(body): Json<RegisterStartBody>,
) -> Response {
    if !auth_origin_ok(&auth, &headers) {
        return (StatusCode::FORBIDDEN, Json(json!({"error": "invalid origin"}))).into_response();
    }
    let session = session_cookie(&headers);
    match auth.start_registration(body.pairing_code.as_deref(), session.as_deref(), body.label) {
        Ok((challenge_id, ccr)) => {
            let mut val = serde_json::to_value(ccr).unwrap_or_default();
            if let Some(obj) = val.as_object_mut() {
                obj.insert("challengeId".into(), json!(challenge_id));
            }
            (StatusCode::OK, [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))], Json(val)).into_response()
        }
        Err(error) => (StatusCode::BAD_REQUEST, Json(json!({"error": format!("{error:#}")}))).into_response(),
    }
}

async fn register_finish(
    State(auth): State<Arc<AuthRuntime>>,
    headers: HeaderMap,
    Json(body): Json<RegisterFinishBody>,
) -> Response {
    if !auth_origin_ok(&auth, &headers) {
        return (StatusCode::FORBIDDEN, Json(json!({"error": "invalid origin"}))).into_response();
    }
    let session = session_cookie(&headers);
    match auth.finish_registration(
        &body.challenge_id,
        body.pairing_code.as_deref(),
        session.as_deref(),
        &body.credential,
    ) {
        Ok(token) => (
            StatusCode::OK,
            [
                (header::SET_COOKIE, set_session_cookie(&token)),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            ],
            Json(json!({"ok": true})),
        )
            .into_response(),
        Err(error) => (StatusCode::BAD_REQUEST, Json(json!({"error": format!("{error:#}")}))).into_response(),
    }
}

async fn login_start(State(auth): State<Arc<AuthRuntime>>, headers: HeaderMap) -> Response {
    if !auth_origin_ok(&auth, &headers) {
        return (StatusCode::FORBIDDEN, Json(json!({"error": "invalid origin"}))).into_response();
    }
    match auth.start_login() {
        Ok((challenge_id, rcr)) => {
            let mut val = serde_json::to_value(rcr).unwrap_or_default();
            if let Some(obj) = val.as_object_mut() {
                obj.insert("challengeId".into(), json!(challenge_id));
            }
            (StatusCode::OK, [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))], Json(val)).into_response()
        }
        Err(error) => (StatusCode::BAD_REQUEST, Json(json!({"error": format!("{error:#}")}))).into_response(),
    }
}

async fn login_finish(
    State(auth): State<Arc<AuthRuntime>>,
    headers: HeaderMap,
    Json(body): Json<LoginFinishBody>,
) -> Response {
    if !auth_origin_ok(&auth, &headers) {
        return (StatusCode::FORBIDDEN, Json(json!({"error": "invalid origin"}))).into_response();
    }
    match auth.finish_login(&body.challenge_id, &body.credential) {
        Ok(token) => (
            StatusCode::OK,
            [
                (header::SET_COOKIE, set_session_cookie(&token)),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            ],
            Json(json!({"ok": true})),
        )
            .into_response(),
        Err(error) => (StatusCode::UNAUTHORIZED, Json(json!({"error": format!("{error:#}")}))).into_response(),
    }
}

async fn logout(State(auth): State<Arc<AuthRuntime>>, headers: HeaderMap) -> Response {
    if !auth_origin_ok(&auth, &headers) {
        return (StatusCode::FORBIDDEN, Json(json!({"error": "invalid origin"}))).into_response();
    }
    if let Some(token) = session_cookie(&headers) {
        auth.revoke_session(&token);
    }
    (
        StatusCode::OK,
        [(header::SET_COOKIE, clear_session_cookie()), (header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({"ok": true})),
    )
        .into_response()
}
