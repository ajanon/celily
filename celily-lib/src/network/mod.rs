mod forward;
mod handler;
pub mod params;
mod proxelar;
mod relay;
pub mod rule;

use std::collections::HashMap;
use std::path::Path;

pub(crate) use forward::socket_name;
pub use forward::{ForwardError, SocketForwards};
pub(crate) use handler::DEFAULT_METHODS;
pub use params::NetworkParams;
pub(crate) use proxelar::HTTP_SOCKET;
pub use proxelar::{ProxelarError, ProxelarGuard};
pub use relay::{Relay, RelayError};
pub use rule::{AuthConfig, HttpScheme, NetworkRule, QuotaConfig};

use crate::mount::SocketMount;
use crate::secrets::{SecretError, SecretProvider};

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

    /// A socket mount failed to start.
    #[error(transparent)]
    Forward(#[from] ForwardError),
}

/// Wrapper holding the RAII guards of the instance's ways out: the HTTP
/// proxy and the socket mounts, both serving its sockets directory.
///
/// Callers should drop the `InstanceGuard` *before* dropping this guard
/// so the instance is gone before the proxy stops and the directory the
/// instance mounts is removed.
pub struct NetworkIsolation {
    /// Declared before `proxy`: stopped before their directory is removed.
    pub sockets: SocketForwards,
    pub proxy: ProxelarGuard,
}

impl NetworkIsolation {
    /// Full setup. Starts the in-process proxy and the socket mounts, their
    /// directory in `runtime_dir`, and returns the isolation guard and the
    /// PEM-encoded CA certificate.
    pub(crate) async fn setup(
        runtime_dir: &Path,
        network: &NetworkParams,
        sockets: &[SocketMount],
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
            ProxelarGuard::start(runtime_dir, network.allow.clone(), auth_secrets).await?;
        let sockets = SocketForwards::start(&proxy.sockets_dir, sockets)?;

        Ok((Self { sockets, proxy }, ca_cert))
    }
}
