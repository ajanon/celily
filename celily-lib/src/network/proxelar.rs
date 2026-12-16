//! In-process proxelar: the HTTP forward proxy of one instance.
//!
//! It runs as a task on the caller's tokio runtime, serving a unix socket in
//! a directory mounted into the instance, where a relay passes it the guest's
//! connections. The CA is generated in a private directory under
//! `$XDG_RUNTIME_DIR` before the proxy starts: its certificate goes into the
//! instance, its key stays on the host. The sockets directory is in there
//! too. [`ProxelarGuard`] stops the task and removes the private directory
//! on drop.

use std::collections::HashMap;
use std::fs::Permissions;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::{env, fs, future, io};

use proxyapi::ca::Ssl;
use proxyapi::{Proxy, ProxyConfig, ProxyMode, UpstreamTlsConfig};
use tokio::net::UnixListener;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use super::handler::CelilyHandler;
use super::rule::NetworkRule;
use crate::CleanupDir;

/// The HTTP relay's socket, in the sockets directory.
pub(crate) const HTTP_SOCKET: &str = "http.sock";

/// Errors that can occur when starting proxelar.
#[derive(Debug, thiserror::Error)]
pub enum ProxelarError {
    /// An I/O error with context describing the operation that failed.
    #[error("{context}: {source}")]
    Io { context: String, source: io::Error },

    /// proxelar returned an error.
    #[error(transparent)]
    Proxy(#[from] proxyapi::Error),

    /// A spawned task panicked.
    #[error("proxelar task panicked: {0}")]
    TaskPanic(String),

    /// A required environment variable is not set.
    #[error("environment variable {var} is not set")]
    MissingEnv { var: &'static str },

    /// The generated CA certificate is not UTF-8.
    #[error("the proxelar CA certificate is not UTF-8: {0}")]
    CaCertEncoding(#[from] std::string::FromUtf8Error),
}

impl ProxelarError {
    fn io_ctx(context: impl Into<String>, source: io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }
}

/// RAII guard for the in-process proxelar of one instance.
///
/// Dropping it aborts the HTTP proxy task (its listener closes; open
/// connections end with the instance) and then removes the private
/// directory.
pub struct ProxelarGuard {
    /// The directory of sockets to mount into the instance, read-only.
    pub(crate) sockets_dir: PathBuf,
    http: JoinHandle<()>,
    _ca_dir: CleanupDir,
}

impl ProxelarGuard {
    /// Start the HTTP proxy, enforcing `rules`.
    ///
    /// Returns with the socket bound, and the PEM-encoded CA certificate
    /// the instance must trust. Connections wait in the backlog until the
    /// task accepts them; a task that fails logs it.
    pub(crate) async fn start(
        rules: Vec<NetworkRule>,
        auth_secrets: HashMap<String, String>,
    ) -> Result<(Self, String), ProxelarError> {
        // proxelar builds its TLS servers with the process-wide rustls
        // provider. rustls picks none by itself when both ring and
        // aws-lc-rs are compiled in, which they are here. An error means
        // one is installed already.
        let _ = rustls::crypto::ring::default_provider().install_default();

        let runtime_dir = env::var_os("XDG_RUNTIME_DIR").ok_or(ProxelarError::MissingEnv {
            var: "XDG_RUNTIME_DIR",
        })?;
        // Not the instance name: its 63 characters would push the socket
        // paths below past the 108 bytes of a unix socket address.
        let id = uuid::Uuid::new_v4().simple().to_string();
        let ca_dir = PathBuf::from(runtime_dir).join(format!("celily-proxelar-{}", &id[..8]));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&ca_dir)
            .map_err(|e| ProxelarError::io_ctx(format!("creating {}", ca_dir.display()), e))?;
        let ca_dir_guard = CleanupDir::new(ca_dir.clone());
        let ca_cert = generate_ca(&ca_dir).await?;

        // Mounted read-only into the instance, which sees an owner it does
        // not map: open to all, whatever the umask. Bound before the mount:
        // chmod goes by path, and under raw.idmap the instance could swap
        // the socket for a symbolic link.
        let sockets_dir = ca_dir.join("sockets");
        let context = |e| ProxelarError::io_ctx("listening for the relay", e);
        fs::create_dir(&sockets_dir).map_err(context)?;
        fs::set_permissions(&sockets_dir, Permissions::from_mode(0o755)).map_err(context)?;
        let socket = sockets_dir.join(HTTP_SOCKET);
        let http_listener = UnixListener::bind(&socket).map_err(context)?;
        fs::set_permissions(&socket, Permissions::from_mode(0o666)).map_err(context)?;

        info!(dir = %ca_dir.display(), "starting proxelar");

        let http_proxy = Proxy::new(proxy_config(&ca_dir));
        let http_handler = CelilyHandler::new(rules, auth_secrets);
        let http = tokio::spawn(async move {
            let served =
                http_proxy.serve_with_handler(http_listener, http_handler, future::pending());
            if let Err(error) = served.await {
                warn!(%error, "the HTTP proxy failed: HTTP no longer works in the instance");
            }
        });

        let guard = Self {
            sockets_dir,
            http,
            _ca_dir: ca_dir_guard,
        };
        Ok((guard, ca_cert))
    }
}

impl Drop for ProxelarGuard {
    fn drop(&mut self) {
        info!("stopping proxelar");
        self.http.abort();
    }
}

/// Generate the CA in `dir` and return its PEM certificate.
async fn generate_ca(dir: &Path) -> Result<String, ProxelarError> {
    let dir = dir.to_path_buf();
    let ssl = tokio::task::spawn_blocking(move || Ssl::load_or_generate(&dir))
        .await
        .map_err(|e| ProxelarError::TaskPanic(e.to_string()))??;
    Ok(String::from_utf8(ssl.ca_cert_pem().to_vec())?)
}

fn proxy_config(ca_dir: &Path) -> ProxyConfig {
    // Nothing reads the events: with the receiver dropped, every send
    // fails at once instead of filling the channel.
    let (event_tx, _) = mpsc::channel(1);
    ProxyConfig {
        // Ignored: the listener is celily's.
        addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        mode: ProxyMode::Forward,
        event_tx,
        ca_dir: ca_dir.to_path_buf(),
        upstream_tls: UpstreamTlsConfig::Default,
        intercept: None,
        body_capture_limit: None,
        replay_rx: None,
    }
}
