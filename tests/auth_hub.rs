//! End-to-end integration tests for the authenticated HTTPS hub:
//! - Real mTLS handshakes with directly trusted self-signed client certificates
//! - Atomic file-backed hot reload of device approvals and revocations (no restart)
//! - Immediate cancellation of active `/wait` long-polls upon device revocation
//! - Browser vs agent route isolation, session cookies, and pairing-code attempt limits

mod common;

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use briefing::auth::{
    AuthRuntime, AuthStore, ClientTlsConfig, KeySource, SESSION_COOKIE_NAME, generate_client_cert,
    parse_single_cert_pem, write_private_atomic,
};
use briefing::backend::{HubUnreachable, RemoteBackend, Site};
use briefing::content::demo;
use briefing::hub::{Hub, HubConfig, Origin};
use http_body_util::{BodyExt, Empty};

fn browser_https_client(
    server_cert_pem: &str,
) -> hyper_util::client::legacy::Client<
    hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>,
    Empty<bytes::Bytes>,
> {
    let cert = parse_single_cert_pem(server_cert_pem).unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert).unwrap();
    let provider = rustls::crypto::CryptoProvider::get_default().expect("briefing::tls::init installed ring");
    let tls = rustls::ClientConfig::builder_with_provider(Arc::clone(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let https = hyper_rustls::HttpsConnectorBuilder::new().with_tls_config(tls).https_only().enable_http1().build();
    hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new()).build(https)
}

#[tokio::test]
async fn mtls_hot_reload_revocation_and_browser_isolation() {
    briefing::tls::init();
    let state_dir = tempfile::tempdir().unwrap();
    let client_dir = tempfile::tempdir().unwrap();

    // 1. Initialize hub with a self-signed cert for "localhost".
    let store = AuthStore::new(state_dir.path());
    store.init("localhost", false).unwrap();

    // Create a client keypair + self-signed client-auth cert (NOT approved yet).
    let (client_cert_pem, client_key_pem) = generate_client_cert("test-mac").unwrap();
    let client_cert_path = client_dir.path().join("client.pem");
    let client_key_path = client_dir.path().join("client.key");
    write_private_atomic(&client_cert_path, client_cert_pem.as_bytes()).unwrap();
    write_private_atomic(&client_key_path, client_key_pem.as_bytes()).unwrap();

    // Start the dual-listener authenticated hub on ephemeral loopback ports.
    let hub = Arc::new(Hub::new(HubConfig::default()));
    let auth = AuthRuntime::new(store.clone(), "localhost", "https://localhost:8443").unwrap();
    let (site, running, agent_addr) =
        Site::start_authenticated(hub, auth.clone(), IpAddr::V4(Ipv4Addr::LOCALHOST), "localhost", 0, 0).await.unwrap();
    let browser_port = running.local_addr.port();
    let agent_port = agent_addr.port();

    let tls_cfg = ClientTlsConfig {
        server_cert: store.server_cert_path(),
        client_cert: client_cert_path,
        client_key: KeySource::File(client_key_path),
    };
    let agent_url = format!("https://localhost:{agent_port}");
    let remote = RemoteBackend::new_with_tls(&agent_url, Some(&tls_cfg)).unwrap();

    // 2. Unapproved device MUST fail fast with a TLS/auth error (never HubUnreachable).
    let err = remote.list().await.unwrap_err();
    assert!(!err.is::<HubUnreachable>(), "unapproved mTLS device must not be retried as HubUnreachable: {err:#}");

    // 3. Approve the device on disk while the hub is running (hot reload, NO restart).
    tokio::time::sleep(Duration::from_millis(20)).await;
    let approved = store.approve_device("test-mac", &client_cert_pem).unwrap();

    let created = remote.create(demo(), Vec::new(), Origin::default()).await.unwrap();
    // Generated link MUST point to the browser origin, never the agent port!
    assert!(
        created.url.starts_with(&format!("https://localhost:{browser_port}/briefing/")),
        "unexpected briefing URL: {}",
        created.url
    );
    let list = remote.list().await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, created.id);

    // 4. Browser port isolation & session cookie enforcement.
    let server_pem = std::fs::read_to_string(store.server_cert_path()).unwrap();
    let browser_client = browser_https_client(&server_pem);
    let browser_base = format!("https://localhost:{browser_port}");

    // Unauthenticated HTML nav redirects to /auth/register (no passkeys yet), never leaking content.
    let req =
        http::Request::builder().uri(format!("{browser_base}/briefing/{}", created.id)).body(Empty::new()).unwrap();
    let resp = browser_client.request(req).await.unwrap();
    assert_eq!(resp.status(), 303);
    let loc = resp.headers().get("location").unwrap().to_str().unwrap();
    assert!(loc.starts_with("/auth/register?next="), "unexpected redirect: {loc}");

    // Unauthenticated API returns 401 JSON (never HTML).
    let req = http::Request::builder()
        .uri(format!("{browser_base}/api/briefings"))
        .header(briefing::protocol::HEADER, briefing::protocol::PROTOCOL.to_string())
        .body(Empty::new())
        .unwrap();
    let resp = browser_client.request(req).await.unwrap();
    assert_eq!(resp.status(), 401);

    // Agent routes do NOT exist on the browser port (401 unauthenticated, 404 even when signed in).
    let req = http::Request::builder().uri(format!("{browser_base}/agent/briefings")).body(Empty::new()).unwrap();
    let resp = browser_client.request(req).await.unwrap();
    assert_eq!(resp.status(), 401);

    // With a valid session cookie, browser routes and new /api/briefings succeed, while /agent/* is 404.
    let session_token = auth.create_session().unwrap();
    let cookie = format!("{SESSION_COOKIE_NAME}={session_token}");
    let req = http::Request::builder()
        .uri(format!("{browser_base}/agent/briefings"))
        .header("cookie", &cookie)
        .body(Empty::new())
        .unwrap();
    let resp = browser_client.request(req).await.unwrap();
    assert_eq!(resp.status(), 404);
    let req = http::Request::builder()
        .uri(format!("{browser_base}/api/briefings"))
        .header("cookie", &cookie)
        .header(briefing::protocol::HEADER, briefing::protocol::PROTOCOL.to_string())
        .body(Empty::new())
        .unwrap();
    let resp = browser_client.request(req).await.unwrap();
    assert_eq!(resp.status(), 200);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["briefings"].as_array().unwrap().len(), 1);

    // 5. Hot-reload revocation aborts an in-flight `/wait` long poll immediately!
    let wait_remote = remote.clone();
    let wait_id = created.id.clone();
    let wait_task =
        tokio::spawn(async move { wait_remote.wait(&wait_id, Duration::from_secs(30), Duration::from_secs(5)).await });
    tokio::time::sleep(Duration::from_millis(150)).await;
    store.revoke_device(&approved.id).unwrap();

    let wait_res = tokio::time::timeout(Duration::from_secs(5), wait_task)
        .await
        .expect("revoked device wait must abort promptly, not hang")
        .unwrap();
    let wait_err = wait_res.unwrap_err();
    assert!(!wait_err.is::<HubUnreachable>(), "revocation must be fatal, not HubUnreachable: {wait_err:#}");

    // Subsequent request on the same client is also rejected.
    let err_after = remote.list().await.unwrap_err();
    assert!(!err_after.is::<HubUnreachable>(), "post-revocation error must be fatal: {err_after:#}");

    // 6. Pairing code attempt limit.
    let (code, _) = store.create_pairing(false).unwrap();
    for _ in 0..5 {
        assert!(auth.start_registration(Some("WRONG-CODE-0000"), None, "test".into()).is_err());
    }
    // Exhausted after 5 failed attempts, even with the right code.
    assert!(auth.start_registration(Some(&code), None, "test".into()).is_err());

    let _ = &site;
    running.stop().await;
}
