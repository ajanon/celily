mod dns_handler;
mod handler;
pub mod params;
mod proxelar;
mod relay;
pub mod rule;

use std::collections::HashMap;

pub use params::NetworkParams;
pub(crate) use proxelar::{DNS_SOCKET, HTTP_SOCKET};
pub use proxelar::{ProxelarError, ProxelarGuard};
pub(crate) use relay::Service;
pub use relay::{Relay, RelayError};
pub use rule::{AuthConfig, HttpScheme, NetworkRule, QuotaConfig};

use crate::secrets::{SecretError, SecretProvider};

/// Whether the instance gets DNS: the DNS filter and its socket on the host,
/// the DNS relay and the systemd-resolved drop-in in the instance. Off while
/// we see whether anything run in an instance needs it: clients behind the
/// HTTP proxy send it the name to connect to, they do not resolve it. To turn
/// it back on, revert the commit that turned it off (tests and docs
/// included).
pub(crate) const DNS: bool = false;

/// Errors that can occur during network isolation setup.
#[derive(Debug, thiserror::Error)]
pub enum NetworkError {
    /// The proxy failed to start.
    #[error(transparent)]
    Proxy(#[from] ProxelarError),

    /// A secret could not be resolved.
    #[error(transparent)]
    Secret(#[from] SecretError),

    /// A relay in the instance failed to start.
    #[error(transparent)]
    Relay(#[from] RelayError),
}

/// Wrapper holding the RAII guards for network isolation.
///
/// Callers should drop the `InstanceGuard` *before* dropping this guard
/// so the instance is gone before the proxy stops and the directory the
/// instance mounts is removed.
pub struct NetworkIsolation {
    pub proxy: ProxelarGuard,
}

impl NetworkIsolation {
    /// Full setup. Starts the in-process proxies, and returns the isolation
    /// guard and the PEM-encoded CA certificate.
    pub(crate) async fn setup(
        network: &NetworkParams,
        provider: Option<&dyn SecretProvider<Error = SecretError>>,
    ) -> Result<(Self, String), NetworkError> {
        // Resolve auth secrets (each unique name once).
        let mut auth_secrets: HashMap<String, String> = HashMap::new();
        for rule in &network.allow {
            if let NetworkRule::Http {
                auth: Some(auth), ..
            } = rule
                && !auth_secrets.contains_key(&auth.secret)
            {
                let p = provider.ok_or_else(|| SecretError::NoProvider {
                    secret: auth.secret.clone(),
                })?;
                let value = p.resolve(&auth.secret).await?;
                auth_secrets.insert(auth.secret.clone(), value);
            }
        }

        let (proxy, ca_cert) =
            ProxelarGuard::start(network.allow.clone(), auth_secrets, network.dns_upstream).await?;

        Ok((Self { proxy }, ca_cert))
    }
}
