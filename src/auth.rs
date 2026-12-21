//! Authentication and TLS material for the authenticated HTTPS hub:
//! - Self-signed server and client X.509 certificates (P-256 ECDSA, 395-day validity).
//! - Direct trust of individual client leaves (mTLS) with atomic file-backed hot reload.
//! - WebAuthn passkeys and hashed opaque browser sessions.
//! - Key storage in macOS login Keychain (via `/usr/bin/security`) or `0600` files.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::Rng;
use rcgen::{
    CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose,
    PKCS_ECDSA_P256_SHA256, SanType,
};
use rustls::client::danger::ServerCertVerifier;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, UnixTime};
use rustls::server::WebPkiClientVerifier;
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, Error as TlsError, RootCertStore, ServerConfig, SignatureScheme};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use url::Url;
use webauthn_rs::prelude::{
    CreationChallengeResponse, Passkey, PasskeyAuthentication, PasskeyRegistration, PublicKeyCredential,
    RegisterPublicKeyCredential, RequestChallengeResponse, Uuid, Webauthn, WebauthnBuilder,
};

use crate::tls::ring_provider;

pub const DEFAULT_KEYCHAIN_SERVICE: &str = "dev.hayworks.briefing.client";
pub const SESSION_COOKIE_NAME: &str = "__Host-briefing_session";
pub const SESSION_INACTIVE_TTL: u64 = 30 * 86_400;
pub const SESSION_ABSOLUTE_TTL: u64 = 90 * 86_400;
const CHALLENGE_TTL: Duration = Duration::from_secs(300);
const PAIRING_TTL_SECS: u64 = 600;
const PAIRING_MAX_ATTEMPTS: u32 = 5;
const CERT_VALIDITY_DAYS: i64 = 395;

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub fn fingerprint_der(der: &[u8]) -> String {
    format!("sha256:{}", sha256_hex(der))
}

pub fn parse_single_cert_pem(pem: &str) -> anyhow::Result<CertificateDer<'static>> {
    let mut certs = Vec::new();
    for item in CertificateDer::pem_slice_iter(pem.as_bytes()) {
        certs.push(item.context("invalid PEM certificate")?);
    }
    anyhow::ensure!(certs.len() == 1, "expected exactly 1 certificate in PEM, found {}", certs.len());
    Ok(certs.remove(0))
}

pub fn fingerprint_pem(pem: &str) -> anyhow::Result<String> {
    let cert = parse_single_cert_pem(pem)?;
    Ok(fingerprint_der(cert.as_ref()))
}

fn random_token(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

fn random_pairing_code() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut buf = [0u8; 12];
    rand::rng().fill_bytes(&mut buf);
    let chars: Vec<char> = buf.iter().map(|b| ALPHABET[(*b as usize) % ALPHABET.len()] as char).collect();
    format!(
        "{}-{}-{}",
        chars[0..4].iter().collect::<String>(),
        chars[4..8].iter().collect::<String>(),
        chars[8..12].iter().collect::<String>()
    )
}

/// Normalize a user-entered pairing code (uppercase, strip whitespace/dashes).
pub fn normalize_pairing_code(code: &str) -> String {
    code.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_uppercase()).collect()
}

/// Expand leading `~/` against `$HOME`.
pub fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(path)
}

/// Where a client private key lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeySource {
    File(PathBuf),
    Keychain { service: String, account: String },
}

impl KeySource {
    /// Parse `keychain:<service>/<account>`, `keychain:<service>` (default account `"default"`),
    /// or a filesystem path (supporting `~/`).
    pub fn parse(spec: &str) -> Self {
        if let Some(rest) = spec.strip_prefix("keychain:") {
            let (service, account) = match rest.split_once('/') {
                Some((s, a)) if !s.is_empty() && !a.is_empty() => (s.to_string(), a.to_string()),
                _ => (
                    if rest.is_empty() { DEFAULT_KEYCHAIN_SERVICE.to_string() } else { rest.to_string() },
                    "default".to_string(),
                ),
            };
            Self::Keychain { service, account }
        } else {
            Self::File(expand_tilde(spec))
        }
    }

    pub fn spec(&self) -> String {
        match self {
            Self::File(path) => path.display().to_string(),
            Self::Keychain { service, account } => format!("keychain:{service}/{account}"),
        }
    }

    pub fn load_pem(&self) -> anyhow::Result<String> {
        match self {
            Self::File(path) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    let meta = fs::metadata(path).with_context(|| format!("read key {}", path.display()))?;
                    anyhow::ensure!(
                        meta.mode() & 0o077 == 0,
                        "client key {} has overly broad permissions (expected 0600)",
                        path.display()
                    );
                }
                fs::read_to_string(path).with_context(|| format!("read key {}", path.display()))
            }
            Self::Keychain { service, account } => keychain_read(service, account),
        }
    }

    pub fn save_pem(&self, pem: &str) -> anyhow::Result<()> {
        match self {
            Self::File(path) => {
                if let Some(parent) = path.parent() {
                    ensure_private_dir(parent)?;
                }
                write_private_atomic(path, pem.as_bytes())
            }
            Self::Keychain { service, account } => keychain_write(service, account, pem),
        }
    }
}

#[cfg(target_os = "macos")]
fn keychain_write(service: &str, account: &str, pem: &str) -> anyhow::Result<()> {
    // Store base64 of the PEM so it is a single line with no quotes/newlines for `security -i`.
    let encoded = URL_SAFE_NO_PAD.encode(pem.as_bytes());
    let mut child = std::process::Command::new("/usr/bin/security")
        .arg("-i")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("spawn /usr/bin/security")?;
    {
        let stdin = child.stdin.as_mut().context("open security stdin")?;
        writeln!(stdin, "add-generic-password -U -a \"{account}\" -s \"{service}\" -w \"{encoded}\"")?;
    }
    let output = child.wait_with_output()?;
    anyhow::ensure!(
        output.status.success(),
        "macOS Keychain write failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn keychain_write(_service: &str, _account: &str, _pem: &str) -> anyhow::Result<()> {
    anyhow::bail!("macOS Keychain storage is only available on macOS; use a 0600 file path instead")
}

#[cfg(target_os = "macos")]
fn keychain_read(service: &str, account: &str) -> anyhow::Result<String> {
    let output = std::process::Command::new("/usr/bin/security")
        .args(["find-generic-password", "-a", account, "-s", service, "-w"])
        .output()
        .context("run /usr/bin/security")?;
    anyhow::ensure!(
        output.status.success(),
        "could not read client key from macOS Keychain ({service}/{account}): {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let raw = String::from_utf8(output.stdout).context("non-UTF-8 keychain item")?;
    let trimmed = raw.trim();
    if trimmed.starts_with("-----BEGIN ") {
        return Ok(trimmed.to_string());
    }
    let decoded = URL_SAFE_NO_PAD.decode(trimmed).context("decode keychain PEM")?;
    String::from_utf8(decoded).context("decoded keychain PEM is not UTF-8")
}

#[cfg(not(target_os = "macos"))]
fn keychain_read(_service: &str, _account: &str) -> anyhow::Result<String> {
    anyhow::bail!("macOS Keychain storage is only available on macOS; use a 0600 file path instead")
}

pub fn ensure_private_dir(dir: &Path) -> anyhow::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub fn write_private_atomic(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let parent = path.parent().context("path has no parent directory")?;
    ensure_private_dir(parent)?;
    let tmp = parent.join(format!(".tmp-{}-{}", std::process::id(), random_token(8)));
    {
        let mut file = File::create(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Generate a self-signed P-256 server certificate valid for 395 days for `hostname`.
pub fn generate_server_cert(hostname: &str) -> anyhow::Result<(String, String)> {
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, hostname);
    params.distinguished_name = dn;
    params.is_ca = IsCa::ExplicitNoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.subject_alt_names = vec![SanType::DnsName(hostname.try_into().context("invalid DNS hostname")?)];
    let now = time::OffsetDateTime::now_utc();
    params.not_before = now - time::Duration::minutes(5);
    params.not_after = now + time::Duration::days(CERT_VALIDITY_DAYS);
    let cert = params.self_signed(&key)?;
    Ok((cert.pem(), key.serialize_pem()))
}

/// Generate a self-signed P-256 client-auth certificate valid for 395 days for `label`.
pub fn generate_client_cert(label: &str) -> anyhow::Result<(String, String)> {
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, label);
    params.distinguished_name = dn;
    params.is_ca = IsCa::ExplicitNoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
    let now = time::OffsetDateTime::now_utc();
    params.not_before = now - time::Duration::minutes(5);
    params.not_after = now + time::Duration::days(CERT_VALIDITY_DAYS);
    let cert = params.self_signed(&key)?;
    Ok((cert.pem(), key.serialize_pem()))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceRecord {
    pub id: String,
    pub name: String,
    pub fingerprint: String,
    pub cert_pem: String,
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<u64>,
}

impl DeviceRecord {
    pub fn is_active(&self) -> bool {
        self.revoked_at.is_none()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PasskeyRecord {
    pub id: String,
    pub label: String,
    pub passkey: Passkey,
    pub created_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PasskeyFile {
    pub user_id: Uuid,
    pub passkeys: Vec<PasskeyRecord>,
}

impl Default for PasskeyFile {
    fn default() -> Self {
        Self { user_id: Uuid::new_v4(), passkeys: Vec::new() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRecord {
    pub id_hash: String,
    pub created_at: u64,
    pub last_seen_at: u64,
    pub expires_at: u64,
    pub absolute_expires_at: u64,
}

impl SessionRecord {
    pub fn is_valid(&self, now: u64) -> bool {
        now < self.expires_at && now < self.absolute_expires_at
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingRecord {
    pub code_hash: String,
    pub created_at: u64,
    pub expires_at: u64,
    pub attempts: u32,
    pub max_attempts: u32,
}

/// On-disk store under `<state_dir>/auth/`.
#[derive(Debug, Clone)]
pub struct AuthStore {
    dir: PathBuf,
}

impl AuthStore {
    pub fn new(state_dir: &Path) -> Self {
        Self { dir: state_dir.join("auth") }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn server_cert_path(&self) -> PathBuf {
        self.dir.join("server.pem")
    }

    pub fn server_key_path(&self) -> PathBuf {
        self.dir.join("server.key")
    }

    fn devices_path(&self) -> PathBuf {
        self.dir.join("devices.json")
    }

    fn passkeys_path(&self) -> PathBuf {
        self.dir.join("passkeys.json")
    }

    fn sessions_path(&self) -> PathBuf {
        self.dir.join("sessions.json")
    }

    fn pairing_path(&self) -> PathBuf {
        self.dir.join("pairing.json")
    }

    pub fn is_initialized(&self) -> bool {
        self.server_cert_path().is_file() && self.server_key_path().is_file()
    }

    /// Initialize the hub's auth store and self-signed server certificate.
    pub fn init(&self, hostname: &str, force: bool) -> anyhow::Result<String> {
        ensure_private_dir(&self.dir)?;
        if self.is_initialized() && !force {
            let pem = fs::read_to_string(self.server_cert_path())?;
            return fingerprint_pem(&pem);
        }
        let (cert_pem, key_pem) = generate_server_cert(hostname)?;
        let fp = fingerprint_pem(&cert_pem)?;
        write_private_atomic(&self.server_key_path(), key_pem.as_bytes())?;
        write_private_atomic(&self.server_cert_path(), cert_pem.as_bytes())?;
        if !self.devices_path().exists() {
            self.save_devices(&[])?;
        }
        if !self.passkeys_path().exists() {
            self.save_passkeys(&PasskeyFile::default())?;
        }
        if !self.sessions_path().exists() {
            self.save_sessions(&[])?;
        }
        Ok(fp)
    }

    pub fn load_server_identity(&self) -> anyhow::Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
        anyhow::ensure!(
            self.is_initialized(),
            "authenticated hub is not initialized in {}; run `briefing auth init --hostname <host>`",
            self.dir.display()
        );
        let cert_pem = fs::read_to_string(self.server_cert_path()).context("read server.pem")?;
        let cert = parse_single_cert_pem(&cert_pem)?;
        let key_pem = fs::read_to_string(self.server_key_path()).context("read server.key")?;
        let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).context("parse server.key PEM")?;
        Ok((vec![cert], key))
    }

    pub fn load_devices(&self) -> anyhow::Result<Vec<DeviceRecord>> {
        read_json_or_default(&self.devices_path())
    }

    pub fn save_devices(&self, devices: &[DeviceRecord]) -> anyhow::Result<()> {
        write_json_private(&self.devices_path(), devices)
    }

    pub fn approve_device(&self, name: &str, cert_pem: &str) -> anyhow::Result<DeviceRecord> {
        let cert = parse_single_cert_pem(cert_pem)?;
        let fingerprint = fingerprint_der(cert.as_ref());
        let mut devices = self.load_devices()?;
        if let Some(existing) = devices.iter().find(|d| d.fingerprint == fingerprint && d.is_active()) {
            return Ok(existing.clone());
        }
        let record = DeviceRecord {
            id: format!("dev-{}", random_token(6).to_lowercase()),
            name: name.to_string(),
            fingerprint,
            cert_pem: cert_pem.trim().to_string() + "\n",
            created_at: now_secs(),
            revoked_at: None,
        };
        devices.push(record.clone());
        self.save_devices(&devices)?;
        Ok(record)
    }

    pub fn revoke_device(&self, id_or_name: &str) -> anyhow::Result<Option<DeviceRecord>> {
        let mut devices = self.load_devices()?;
        let now = now_secs();
        let mut revoked = None;
        for device in &mut devices {
            if device.is_active()
                && (device.id == id_or_name || device.name == id_or_name || device.fingerprint == id_or_name)
            {
                device.revoked_at = Some(now);
                revoked = Some(device.clone());
            }
        }
        if revoked.is_some() {
            self.save_devices(&devices)?;
        }
        Ok(revoked)
    }

    pub fn load_passkeys(&self) -> anyhow::Result<PasskeyFile> {
        read_json_or_default(&self.passkeys_path())
    }

    pub fn save_passkeys(&self, file: &PasskeyFile) -> anyhow::Result<()> {
        write_json_private(&self.passkeys_path(), file)
    }

    pub fn load_sessions(&self) -> anyhow::Result<Vec<SessionRecord>> {
        read_json_or_default(&self.sessions_path())
    }

    pub fn save_sessions(&self, sessions: &[SessionRecord]) -> anyhow::Result<()> {
        write_json_private(&self.sessions_path(), sessions)
    }

    pub fn revoke_all_sessions(&self) -> anyhow::Result<usize> {
        let count = self.load_sessions()?.len();
        self.save_sessions(&[])?;
        Ok(count)
    }

    pub fn create_pairing(&self, reset: bool) -> anyhow::Result<(String, u64)> {
        ensure_private_dir(&self.dir)?;
        if reset {
            self.save_sessions(&[])?;
        }
        let code = random_pairing_code();
        let now = now_secs();
        let expires_at = now + PAIRING_TTL_SECS;
        let record = PairingRecord {
            code_hash: sha256_hex(normalize_pairing_code(&code).as_bytes()),
            created_at: now,
            expires_at,
            attempts: 0,
            max_attempts: PAIRING_MAX_ATTEMPTS,
        };
        write_json_private(&self.pairing_path(), &record)?;
        Ok((code, expires_at))
    }

    pub fn load_pairing(&self) -> anyhow::Result<Option<PairingRecord>> {
        if !self.pairing_path().exists() {
            return Ok(None);
        }
        let bytes = fs::read(self.pairing_path())?;
        Ok(Some(serde_json::from_slice(&bytes)?))
    }

    pub fn save_pairing(&self, record: Option<&PairingRecord>) -> anyhow::Result<()> {
        match record {
            Some(r) => write_json_private(&self.pairing_path(), r),
            None => {
                let _ = fs::remove_file(self.pairing_path());
                Ok(())
            }
        }
    }
}

fn read_json_or_default<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> anyhow::Result<T> {
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error.into()),
    }
}

fn write_json_private<T: Serialize + ?Sized>(path: &Path, value: &T) -> anyhow::Result<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    write_private_atomic(path, &bytes)
}

struct DeviceSnapshot {
    mtime: Option<SystemTime>,
    active_fingerprints: HashSet<String>,
    verifier: Option<Arc<dyn ClientCertVerifier>>,
}

struct PendingChallenge<T> {
    state: T,
    expires: Instant,
}

/// Live server-side auth state with atomic file-backed hot reload.
pub struct AuthRuntime {
    pub store: AuthStore,
    pub browser_origin: String,
    pub webauthn: Webauthn,
    devices: RwLock<DeviceSnapshot>,
    revocation_tx: watch::Sender<u64>,
    reg_challenges: RwLock<HashMap<String, PendingChallenge<(PasskeyRegistration, String)>>>,
    auth_challenges: RwLock<HashMap<String, PendingChallenge<PasskeyAuthentication>>>,
}

impl AuthRuntime {
    pub fn new(store: AuthStore, hostname: &str, browser_origin: &str) -> anyhow::Result<Arc<Self>> {
        let origin_url = Url::parse(browser_origin).context("invalid browser origin URL")?;
        let webauthn = WebauthnBuilder::new(hostname, &origin_url)
            .context("build WebAuthn relying party")?
            .rp_name("Briefing")
            .build()
            .context("finalize WebAuthn")?;
        let snapshot = build_device_snapshot(&store)?;
        let (revocation_tx, _) = watch::channel(0u64);
        Ok(Arc::new(Self {
            store,
            browser_origin: browser_origin.trim_end_matches('/').to_string(),
            webauthn,
            devices: RwLock::new(snapshot),
            revocation_tx,
            reg_challenges: RwLock::new(HashMap::new()),
            auth_challenges: RwLock::new(HashMap::new()),
        }))
    }

    pub fn subscribe_revocations(&self) -> watch::Receiver<u64> {
        self.revocation_tx.subscribe()
    }

    /// Reload `devices.json` if its mtime changed on disk. Bumps the revocation watch channel
    /// whenever any previously active device is no longer active.
    pub fn refresh_devices_if_changed(&self) {
        let disk_mtime = fs::metadata(self.store.devices_path()).ok().and_then(|m| m.modified().ok());
        let needs_reload = {
            let guard = self.devices.read().unwrap();
            guard.mtime != disk_mtime
        };
        if !needs_reload {
            return;
        }
        let Ok(next) = build_device_snapshot(&self.store) else {
            tracing::warn!("could not reload devices.json; keeping previous trust snapshot");
            return;
        };
        let revoked_any = {
            let mut guard = self.devices.write().unwrap();
            let removed = guard.active_fingerprints.iter().any(|fp| !next.active_fingerprints.contains(fp));
            *guard = next;
            removed
        };
        if revoked_any {
            self.revocation_tx.send_modify(|epoch| *epoch = epoch.wrapping_add(1));
        }
    }

    pub fn is_device_active(&self, fingerprint: &str) -> bool {
        self.refresh_devices_if_changed();
        self.devices.read().unwrap().active_fingerprints.contains(fingerprint)
    }

    pub fn browser_tls_config(&self) -> anyhow::Result<Arc<ServerConfig>> {
        let (certs, key) = self.store.load_server_identity()?;
        let mut config = ServerConfig::builder_with_provider(ring_provider().into())
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .context("build browser TLS ServerConfig")?;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(config))
    }

    pub fn agent_tls_config(self: &Arc<Self>) -> anyhow::Result<Arc<ServerConfig>> {
        let (certs, key) = self.store.load_server_identity()?;
        let verifier = Arc::new(DynamicClientCertVerifier { runtime: Arc::clone(self) });
        let mut config = ServerConfig::builder_with_provider(ring_provider().into())
            .with_safe_default_protocol_versions()?
            .with_client_cert_verifier(verifier)
            .with_single_cert(certs, key)
            .context("build agent mTLS ServerConfig")?;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        // Disable TLS session resumption so revoked devices cannot resume old sessions.
        config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
        Ok(Arc::new(config))
    }

    // --- Browser sessions ---

    pub fn create_session(&self) -> anyhow::Result<String> {
        let token = random_token(32);
        let now = now_secs();
        let record = SessionRecord {
            id_hash: sha256_hex(token.as_bytes()),
            created_at: now,
            last_seen_at: now,
            expires_at: now + SESSION_INACTIVE_TTL,
            absolute_expires_at: now + SESSION_ABSOLUTE_TTL,
        };
        let mut sessions = self.store.load_sessions()?;
        sessions.retain(|s| s.is_valid(now));
        sessions.push(record);
        self.store.save_sessions(&sessions)?;
        Ok(token)
    }

    pub fn validate_session(&self, token: &str) -> bool {
        let now = now_secs();
        let hash = sha256_hex(token.as_bytes());
        let Ok(mut sessions) = self.store.load_sessions() else {
            return false;
        };
        let mut valid = false;
        let mut dirty = false;
        for session in &mut sessions {
            if session.id_hash == hash && session.is_valid(now) {
                valid = true;
                // Roll the inactivity expiry at most once per hour to avoid write amplification.
                if now.saturating_sub(session.last_seen_at) >= 3600 {
                    session.last_seen_at = now;
                    session.expires_at = (now + SESSION_INACTIVE_TTL).min(session.absolute_expires_at);
                    dirty = true;
                }
            }
        }
        if dirty {
            sessions.retain(|s| s.is_valid(now));
            let _ = self.store.save_sessions(&sessions);
        }
        valid
    }

    pub fn revoke_session(&self, token: &str) {
        let hash = sha256_hex(token.as_bytes());
        if let Ok(mut sessions) = self.store.load_sessions() {
            let before = sessions.len();
            sessions.retain(|s| s.id_hash != hash);
            if sessions.len() != before {
                let _ = self.store.save_sessions(&sessions);
            }
        }
    }

    // --- WebAuthn passkeys ---

    pub fn has_passkeys(&self) -> bool {
        self.store.load_passkeys().map(|f| !f.passkeys.is_empty()).unwrap_or(false)
    }

    pub fn start_registration(
        &self,
        pairing_code: Option<&str>,
        session_token: Option<&str>,
        label: String,
    ) -> anyhow::Result<(String, CreationChallengeResponse)> {
        // Authorize via either an existing valid session OR a valid single-use pairing code.
        let authed_by_session = session_token.is_some_and(|t| self.validate_session(t));
        if !authed_by_session {
            let code = pairing_code.context("a pairing code from `briefing auth pair` is required")?;
            self.verify_pairing_code(code, false)?;
        }
        let passkeys = self.store.load_passkeys()?;
        let exclude: Vec<_> = passkeys.passkeys.iter().map(|p| p.passkey.cred_id().clone()).collect();
        let (ccr, reg_state) = self
            .webauthn
            .start_passkey_registration(passkeys.user_id, "owner", "Briefing Owner", Some(exclude))
            .context("start passkey registration")?;
        let challenge_id = random_token(24);
        let mut map = self.reg_challenges.write().unwrap();
        let now = Instant::now();
        map.retain(|_, v| v.expires > now);
        map.insert(challenge_id.clone(), PendingChallenge { state: (reg_state, label), expires: now + CHALLENGE_TTL });
        Ok((challenge_id, ccr))
    }

    pub fn finish_registration(
        &self,
        challenge_id: &str,
        pairing_code: Option<&str>,
        session_token: Option<&str>,
        reg: &RegisterPublicKeyCredential,
    ) -> anyhow::Result<String> {
        let pending = self
            .reg_challenges
            .write()
            .unwrap()
            .remove(challenge_id)
            .context("registration challenge expired or already used")?;
        anyhow::ensure!(pending.expires > Instant::now(), "registration challenge expired");
        let (reg_state, label) = pending.state;

        let authed_by_session = session_token.is_some_and(|t| self.validate_session(t));
        if !authed_by_session {
            let code = pairing_code.context("pairing code required")?;
            self.verify_pairing_code(code, true)?;
        }

        let passkey =
            self.webauthn.finish_passkey_registration(reg, &reg_state).context("verify passkey registration")?;
        let mut file = self.store.load_passkeys()?;
        file.passkeys.push(PasskeyRecord {
            id: format!("pk-{}", random_token(6).to_lowercase()),
            label: if label.trim().is_empty() { "Passkey".into() } else { label.trim().to_string() },
            passkey,
            created_at: now_secs(),
        });
        self.store.save_passkeys(&file)?;
        self.create_session()
    }

    pub fn start_login(&self) -> anyhow::Result<(String, RequestChallengeResponse)> {
        let file = self.store.load_passkeys()?;
        anyhow::ensure!(!file.passkeys.is_empty(), "no passkeys registered yet; run `briefing auth pair` on the hub");
        let creds: Vec<Passkey> = file.passkeys.iter().map(|p| p.passkey.clone()).collect();
        let (rcr, auth_state) =
            self.webauthn.start_passkey_authentication(&creds).context("start passkey authentication")?;
        let challenge_id = random_token(24);
        let mut map = self.auth_challenges.write().unwrap();
        let now = Instant::now();
        map.retain(|_, v| v.expires > now);
        map.insert(challenge_id.clone(), PendingChallenge { state: auth_state, expires: now + CHALLENGE_TTL });
        Ok((challenge_id, rcr))
    }

    pub fn finish_login(&self, challenge_id: &str, auth: &PublicKeyCredential) -> anyhow::Result<String> {
        let pending = self
            .auth_challenges
            .write()
            .unwrap()
            .remove(challenge_id)
            .context("login challenge expired or already used")?;
        anyhow::ensure!(pending.expires > Instant::now(), "login challenge expired");

        let result =
            self.webauthn.finish_passkey_authentication(auth, &pending.state).context("verify passkey login")?;
        let mut file = self.store.load_passkeys()?;
        for record in &mut file.passkeys {
            record.passkey.update_credential(&result);
        }
        self.store.save_passkeys(&file)?;
        self.create_session()
    }

    fn verify_pairing_code(&self, code: &str, consume: bool) -> anyhow::Result<()> {
        let mut record =
            self.store.load_pairing()?.context("no active pairing code; run `briefing auth pair` on the hub")?;
        let now = now_secs();
        if now >= record.expires_at || record.attempts >= record.max_attempts {
            self.store.save_pairing(None)?;
            anyhow::bail!("pairing code expired or exhausted; run `briefing auth pair` again");
        }
        let candidate_hash = sha256_hex(normalize_pairing_code(code).as_bytes());
        if candidate_hash != record.code_hash {
            record.attempts += 1;
            if record.attempts >= record.max_attempts {
                self.store.save_pairing(None)?;
            } else {
                self.store.save_pairing(Some(&record))?;
            }
            anyhow::bail!("invalid pairing code");
        }
        if consume {
            self.store.save_pairing(None)?;
        }
        Ok(())
    }
}

fn build_device_snapshot(store: &AuthStore) -> anyhow::Result<DeviceSnapshot> {
    let mtime = fs::metadata(store.devices_path()).ok().and_then(|m| m.modified().ok());
    let devices = store.load_devices()?;
    let mut roots = RootCertStore::empty();
    let mut active_fingerprints = HashSet::new();
    for device in devices.into_iter().filter(|d| d.is_active()) {
        if let Ok(cert) = parse_single_cert_pem(&device.cert_pem)
            && roots.add(cert).is_ok()
        {
            active_fingerprints.insert(device.fingerprint);
        }
    }
    let verifier = if active_fingerprints.is_empty() {
        None
    } else {
        Some(
            WebPkiClientVerifier::builder_with_provider(Arc::new(roots), ring_provider().into())
                .build()
                .context("build WebPkiClientVerifier")?,
        )
    };
    Ok(DeviceSnapshot { mtime, active_fingerprints, verifier })
}

/// Custom `ClientCertVerifier` that hot-reloads `devices.json` on mtime change, delegates X.509
/// and TLS signature verification to stock `WebPkiClientVerifier`, and requires exact leaf match.
#[derive(Debug)]
struct DynamicClientCertVerifier {
    runtime: Arc<AuthRuntime>,
}

impl std::fmt::Debug for AuthRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthRuntime").field("browser_origin", &self.browser_origin).finish()
    }
}

impl ClientCertVerifier for DynamicClientCertVerifier {
    fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, TlsError> {
        self.runtime.refresh_devices_if_changed();
        let fp = fingerprint_der(end_entity.as_ref());
        let verifier = {
            let guard = self.runtime.devices.read().unwrap();
            if !guard.active_fingerprints.contains(&fp) {
                return Err(TlsError::InvalidCertificate(rustls::CertificateError::UnknownIssuer));
            }
            guard.verifier.clone()
        };
        let Some(verifier) = verifier else {
            return Err(TlsError::InvalidCertificate(rustls::CertificateError::UnknownIssuer));
        };
        verifier.verify_client_cert(end_entity, intermediates, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, TlsError> {
        let verifier = self.runtime.devices.read().unwrap().verifier.clone();
        match verifier {
            Some(v) => v.verify_tls12_signature(message, cert, dss),
            None => Err(TlsError::InvalidCertificate(rustls::CertificateError::UnknownIssuer)),
        }
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, TlsError> {
        let verifier = self.runtime.devices.read().unwrap().verifier.clone();
        match verifier {
            Some(v) => v.verify_tls13_signature(message, cert, dss),
            None => Err(TlsError::InvalidCertificate(rustls::CertificateError::UnknownIssuer)),
        }
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        ring_provider().signature_verification_algorithms.supported_schemes()
    }
}

/// Client-side TLS settings for connecting to an authenticated mTLS hub.
#[derive(Debug, Clone)]
pub struct ClientTlsConfig {
    pub server_cert: PathBuf,
    pub client_cert: PathBuf,
    pub client_key: KeySource,
}

/// Server verifier that delegates to stock `WebPkiServerVerifier` with a pinned server cert AND
/// checks the exact leaf SHA-256 fingerprint.
#[derive(Debug)]
struct PinnedServerVerifier {
    inner: Arc<dyn ServerCertVerifier>,
    expected_fingerprint: String,
}

impl ServerCertVerifier for PinnedServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &rustls::pki_types::ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, TlsError> {
        if fingerprint_der(end_entity.as_ref()) != self.expected_fingerprint {
            return Err(TlsError::InvalidCertificate(rustls::CertificateError::UnknownIssuer));
        }
        self.inner.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, TlsError> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, TlsError> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

pub fn build_client_tls_config(tls: &ClientTlsConfig) -> anyhow::Result<rustls::ClientConfig> {
    let server_pem = fs::read_to_string(&tls.server_cert)
        .with_context(|| format!("read server_cert {}", tls.server_cert.display()))?;
    let server_cert = parse_single_cert_pem(&server_pem)?;
    let expected_fingerprint = fingerprint_der(server_cert.as_ref());
    let mut roots = RootCertStore::empty();
    roots.add(server_cert).context("add server_cert to root store")?;
    let provider = Arc::new(ring_provider());
    let inner = rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(roots), Arc::clone(&provider))
        .build()
        .context("build WebPkiServerVerifier")?;
    let verifier = Arc::new(PinnedServerVerifier { inner, expected_fingerprint });

    let client_pem = fs::read_to_string(&tls.client_cert)
        .with_context(|| format!("read client_cert {}", tls.client_cert.display()))?;
    let client_cert = parse_single_cert_pem(&client_pem)?;
    let client_key_pem = tls.client_key.load_pem()?;
    let client_key =
        PrivateKeyDer::from_pem_slice(client_key_pem.as_bytes()).context("parse client private key PEM")?;

    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(vec![client_cert], client_key)
        .context("build mTLS ClientConfig")?;
    Ok(config)
}
