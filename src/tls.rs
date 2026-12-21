//! Select ring explicitly: embedded Tailscale also brings in the aws-lc provider.

/// Install ring as the process-wide rustls crypto provider. Safe to call repeatedly: a
/// second install is refused and the error ignored.
pub fn init() {
    let _ = ring_provider().install_default();
}

#[expect(
    deprecated,
    reason = "ring lacks post-quantum support, but keep the hub and mTLS verifier on the same explicit provider"
)]
pub(crate) fn ring_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}
