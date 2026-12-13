//! One persistent userspace device per hub. Only `enroll` may create an identity or
//! show a login URL; on-demand children run unattended and redirect stderr to a log.

use std::net::Ipv4Addr;
use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use tailscale::{AuthState, Config, Device};
use tokio::time::timeout;

const CONNECT: Duration = Duration::from_secs(20);
const ENROLL: Duration = Duration::from_secs(300);
const LOGIN: &str = "run `briefing enroll` in a terminal on this machine";

// One device per CLI process. After draining HTTP, process exit tears down the
// network runtime. Device::shutdown itself panics (tailscale/tailscale-rs#495).
pub struct Node {
    device: Device,
    pub ip: Ipv4Addr,
}

impl Node {
    /// The caller owns the hub lock throughout enrollment and serving.
    pub async fn connect(dir: &Path, enroll: bool) -> anyhow::Result<Self> {
        let keys = dir.join(".tailscale");
        if !enroll && !keys.try_exists()? {
            anyhow::bail!("no embedded Tailscale identity; {LOGIN}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            anyhow::ensure!(dir.metadata()?.mode() & 0o077 == 0, "{} must be private (chmod 700)", dir.display());
        }
        let mut config = Config::default_with_key_file(&keys).await.context("load Tailscale identity")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&keys, std::fs::Permissions::from_mode(0o600))?;
        }
        let host = briefing::backend::hostname().split('.').next().unwrap_or_default();
        config.requested_hostname = Some(format!("briefing-{host}"));
        let device = timeout(CONNECT, Device::new(&config, None)).await.context("Tailscale startup timed out")??;
        let ip = authorize(&device, enroll).await?;
        Ok(Self { device, ip })
    }

    pub async fn listen(&self, port: u16) -> anyhow::Result<tailscale::axum::Listener> {
        anyhow::ensure!(port != 0, "tailscale-embedded needs a nonzero port");
        Ok(self.device.tcp_listen((self.ip, port).into()).await?.into())
    }
}

async fn authorize(device: &Device, enroll: bool) -> anyhow::Result<Ipv4Addr> {
    let wait = async {
        let mut shown = None;
        // Registration can outlive an address query. Wait for the control plane to
        // confirm approval before asking the data plane for its first address.
        while let AuthState::NotAuthorized(url) = device.is_authorized().await? {
            anyhow::ensure!(enroll, "embedded Tailscale needs approval; {LOGIN}");
            if shown.as_ref() != Some(&url) {
                eprintln!("Approve Briefing's device in your browser within five minutes: {url}");
                shown = Some(url);
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        anyhow::Ok(())
    };
    timeout(if enroll { ENROLL } else { CONNECT }, wait).await.context("Tailscale authorization timed out")??;
    Ok(timeout(CONNECT, device.ipv4_addr()).await.context("timed out waiting for the Tailscale address")??)
}
