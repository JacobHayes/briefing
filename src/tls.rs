//! Select ring explicitly: embedded Tailscale also brings in the aws-lc provider.

/// Install ring as the process-wide rustls crypto provider. Safe to call repeatedly: a
/// second install is refused and the error ignored.
pub fn init() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}
