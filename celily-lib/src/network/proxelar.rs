//! In-process proxelar: the HTTP forward proxy and the DNS filter of one
//! instance.
//!
//! The HTTP proxy runs as a task on the caller's tokio runtime, bound to the
//! bridge gateway. The DNS filter serves the instance's DNS relay: its stdio
//! ([`DnsFilter::serve`]), and, as a task, the first connection to its
//! socket. The CA is generated in a private directory under
//! `$XDG_RUNTIME_DIR` before the proxy starts: its certificate goes into the
//! instance, its key stays on the host. The sockets directory, mounted into
//! the instance, is in there too. [`ProxelarGuard`] stops both tasks and
//! removes the private directory on drop.

use std::collections::HashMap;
use std::fs::Permissions;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{env, fs, future, io};

use proxyapi::ca::Ssl;
use proxyapi::{DnsConfig, Proxy, ProxyConfig, ProxyMode, UpstreamTlsConfig};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpStream, UnixListener};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use super::dns_handler::CelilyDnsHandler;
use super::handler::CelilyHandler;
use super::params::PROXY_PORT;
use super::rule::NetworkRule;
use crate::CleanupDir;
use crate::backend::BridgeSubnet;

/// How long the HTTP proxy gets to start accepting connections.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);

/// The DNS relay's socket, in the sockets directory.
const DNS_SOCKET: &str = "dns.sock";

/// Where the host resolver is read from. Allowed DNS queries go there.
const RESOLV_CONF: &str = "/etc/resolv.conf";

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

    /// The proxy task failed during startup.
    #[error("the proxelar HTTP proxy failed: {0}")]
    Failed(proxyapi::Error),

    /// The proxy task stopped during startup without an error.
    #[error("the proxelar HTTP proxy stopped during startup")]
    Stopped,

    /// A required environment variable is not set.
    #[error("environment variable {var} is not set")]
    MissingEnv { var: &'static str },

    /// The HTTP proxy did not accept connections within the timeout.
    #[error("the proxelar HTTP proxy did not start in time")]
    Timeout,

    /// The generated CA certificate is not UTF-8.
    #[error("the proxelar CA certificate is not UTF-8: {0}")]
    CaCertEncoding(#[from] std::string::FromUtf8Error),

    /// The host resolver configuration names no usable nameserver.
    #[error("no nameserver with an IP address in {RESOLV_CONF}")]
    NoNameserver,
}

impl ProxelarError {
    fn io_ctx(context: impl Into<String>, source: io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }
}

type ProxyTask = JoinHandle<Result<(), proxyapi::Error>>;

/// RAII guard for the in-process proxelar of one instance.
///
/// Dropping it aborts the HTTP proxy and DNS filter tasks (their listeners
/// close; open connections end with the instance) and then removes the
/// private directory.
pub struct ProxelarGuard {
    /// Port of the HTTP proxy on the bridge gateway.
    pub port: u16,
    /// The DNS filter, for the instance's DNS relay.
    pub(crate) dns_filter: DnsFilter,
    /// The directory of sockets to mount into the instance, read-only.
    pub(crate) sockets_dir: PathBuf,
    http: ProxyTask,
    dns: JoinHandle<()>,
    _ca_dir: CleanupDir,
}

impl ProxelarGuard {
    /// Start the HTTP proxy on the gateway of `subnet`, enforcing `rules`
    /// for the clients of `subnet`, and the DNS filter with the same
    /// `rules`. Allowed DNS queries go to `dns_upstream`, or to the host's
    /// first nameserver without one.
    ///
    /// Returns once the HTTP proxy accepts connections, with the
    /// PEM-encoded CA certificate the instance must trust.
    pub(crate) async fn start(
        bridge_name: &str,
        subnet: BridgeSubnet,
        rules: Vec<NetworkRule>,
        auth_secrets: HashMap<String, String>,
        dns_upstream: Option<SocketAddr>,
    ) -> Result<(Self, String), ProxelarError> {
        // proxelar builds its TLS servers with the process-wide rustls
        // provider. rustls picks none by itself when both ring and
        // aws-lc-rs are compiled in, which they are here. An error means
        // one is installed already.
        let _ = rustls::crypto::ring::default_provider().install_default();

        let gateway_ip = IpAddr::V4(subnet.gateway);
        let dns_upstream = match dns_upstream {
            Some(addr) => addr,
            None => SocketAddr::new(host_nameserver()?, 53),
        };
        let runtime_dir = env::var_os("XDG_RUNTIME_DIR").ok_or(ProxelarError::MissingEnv {
            var: "XDG_RUNTIME_DIR",
        })?;
        let ca_dir = PathBuf::from(runtime_dir).join(format!("celily-proxelar-{bridge_name}"));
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
        let dns_socket = sockets_dir.join(DNS_SOCKET);
        let context = |e| ProxelarError::io_ctx("listening for the DNS relay", e);
        fs::create_dir(&sockets_dir).map_err(context)?;
        fs::set_permissions(&sockets_dir, Permissions::from_mode(0o755)).map_err(context)?;
        let dns_listener = UnixListener::bind(&dns_socket).map_err(context)?;
        fs::set_permissions(&dns_socket, Permissions::from_mode(0o666)).map_err(context)?;

        info!(
            gateway = %gateway_ip,
            http_port = PROXY_PORT,
            %dns_upstream,
            "starting proxelar"
        );

        let http_proxy = Proxy::new(proxy_config(
            SocketAddr::new(gateway_ip, PROXY_PORT),
            ProxyMode::Forward,
            &ca_dir,
        ));
        let http_handler = CelilyHandler::new(rules.clone(), auth_secrets, subnet);
        let http = tokio::spawn(async move {
            http_proxy
                .start_with_handler(http_handler, future::pending())
                .await
        });
        let dns_filter = DnsFilter::new(dns_upstream, &rules, ca_dir);
        let dns = tokio::spawn({
            let dns_filter = dns_filter.clone();
            async move {
                if let Err(error) = dns_filter.serve_first(dns_listener).await {
                    warn!(%error, "the DNS relay connection failed");
                }
            }
        });

        let mut guard = Self {
            port: PROXY_PORT,
            dns_filter,
            sockets_dir,
            http,
            dns,
            _ca_dir: ca_dir_guard,
        };
        guard
            .wait_until_ready(SocketAddr::new(gateway_ip, PROXY_PORT))
            .await?;
        Ok((guard, ca_cert))
    }

    /// Wait for the HTTP proxy to accept connections, failing early with
    /// the proxy's own error if its task stops.
    async fn wait_until_ready(&mut self, http_addr: SocketAddr) -> Result<(), ProxelarError> {
        let deadline = tokio::time::Instant::now() + STARTUP_TIMEOUT;
        loop {
            self.check_tasks().await?;
            match tokio::time::timeout_at(deadline, TcpStream::connect(http_addr)).await {
                Ok(Ok(_)) => {
                    self.check_tasks().await?;
                    info!("the proxelar HTTP proxy accepts connections");
                    return Ok(());
                },
                Ok(Err(e)) if e.kind() == io::ErrorKind::ConnectionRefused => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                },
                Ok(Err(e)) => {
                    return Err(ProxelarError::io_ctx("connecting to the HTTP proxy", e));
                },
                Err(_) => return Err(ProxelarError::Timeout),
            }
        }
    }

    /// Fail with the task's own error if the proxy task has stopped.
    async fn check_tasks(&mut self) -> Result<(), ProxelarError> {
        if !self.http.is_finished() {
            return Ok(());
        }
        match (&mut self.http).await {
            Ok(Ok(())) => Err(ProxelarError::Stopped),
            Ok(Err(source)) => Err(ProxelarError::Failed(source)),
            Err(e) => Err(ProxelarError::TaskPanic(e.to_string())),
        }
    }
}

impl Drop for ProxelarGuard {
    fn drop(&mut self) {
        info!("stopping the proxelar HTTP proxy and DNS filter");
        self.http.abort();
        self.dns.abort();
    }
}

/// celily's DNS filter, for connections the caller brings: the queries of
/// the instance, from its DNS relay.
#[derive(Clone)]
pub(crate) struct DnsFilter {
    upstream: SocketAddr,
    handler: CelilyDnsHandler,
    /// Unused in DNS mode, but proxelar's configuration has one: the real
    /// one, never a placeholder a later version could write into.
    ca_dir: PathBuf,
}

impl DnsFilter {
    /// Forward the names of the HTTP rules in `rules` to `upstream`, and
    /// answer every other name with NXDOMAIN.
    pub(crate) fn new(upstream: SocketAddr, rules: &[NetworkRule], ca_dir: PathBuf) -> Self {
        Self {
            upstream,
            handler: CelilyDnsHandler::new(rules),
            ca_dir,
        }
    }

    /// Serve the first connection to `listener`, the DNS relay's, and close
    /// the listener: no later connection is served.
    pub(crate) async fn serve_first(self, listener: UnixListener) -> Result<(), proxyapi::Error> {
        let (stream, _) = listener.accept().await?;
        drop(listener);
        self.serve(stream).await
    }

    /// Serve the queries of `io`, framed as over TCP (RFC 1035 4.2.2),
    /// until the peer closes it.
    pub(crate) async fn serve<S: AsyncRead + AsyncWrite>(
        self,
        io: S,
    ) -> Result<(), proxyapi::Error> {
        let config = proxy_config(
            // Ignored for a connection the caller brings.
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            ProxyMode::Dns {
                config: DnsConfig::new(self.upstream),
            },
            &self.ca_dir,
        );
        Proxy::new(config)
            .serve_connection_with_dns_handler(io, self.handler, future::pending())
            .await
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

fn proxy_config(addr: SocketAddr, mode: ProxyMode, ca_dir: &Path) -> ProxyConfig {
    // Nothing reads the events: with the receiver dropped, every send
    // fails at once instead of filling the channel.
    let (event_tx, _) = mpsc::channel(1);
    ProxyConfig {
        addr,
        mode,
        event_tx,
        ca_dir: ca_dir.to_path_buf(),
        upstream_tls: UpstreamTlsConfig::Default,
        intercept: None,
        body_capture_limit: None,
        replay_rx: None,
    }
}

/// The first nameserver of the host resolver configuration.
fn host_nameserver() -> Result<IpAddr, ProxelarError> {
    let contents = fs::read_to_string(RESOLV_CONF)
        .map_err(|e| ProxelarError::io_ctx(format!("reading {RESOLV_CONF}"), e))?;
    first_nameserver(&contents).ok_or(ProxelarError::NoNameserver)
}

/// The first `nameserver` line of `resolv_conf` holding a plain IP
/// address. Scoped IPv6 addresses (`fe80::1%eth0`) are skipped.
fn first_nameserver(resolv_conf: &str) -> Option<IpAddr> {
    resolv_conf.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        (fields.next() == Some("nameserver"))
            .then(|| fields.next()?.parse().ok())
            .flatten()
    })
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;

    use super::*;

    /// A query for blocked.test, type A, class IN, framed as over TCP.
    const QUERY: &[u8] = &[
        0, 30, // length
        0xbe, 0xef, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, // header: ID, RD, one question
        7, b'b', b'l', b'o', b'c', b'k', b'e', b'd', 4, b't', b'e', b's', b't', 0, // name
        0, 1, 0, 1, // type A, class IN
    ];

    #[tokio::test]
    async fn the_dns_filter_serves_the_first_connection_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dns.sock");
        let listener = UnixListener::bind(&path).unwrap();
        // No rule: no query reaches the upstream.
        let filter = DnsFilter::new("127.0.0.1:9".parse().unwrap(), &[], dir.path().into());
        let served = tokio::spawn(filter.serve_first(listener));

        let mut relay = UnixStream::connect(&path).await.unwrap();
        relay.write_all(QUERY).await.unwrap();
        let mut prefix = [0; 2];
        relay.read_exact(&mut prefix).await.unwrap();
        let mut answer = vec![0; usize::from(u16::from_be_bytes(prefix))];
        relay.read_exact(&mut answer).await.unwrap();
        assert_eq!(answer[..2], [0xbe, 0xef], "the query's ID");
        assert_eq!(answer[2] & 0x80, 0x80, "a response");
        assert_eq!(answer[3] & 0x0f, 3, "NXDOMAIN");

        // Refused, or queued then reset (on connect or read): a child another
        // test forks holds the listener until it execs. Never answered.
        match UnixStream::connect(&path).await {
            Err(error) => assert!(
                matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionRefused | io::ErrorKind::ConnectionReset
                ),
                "{error}"
            ),
            Ok(mut late) => {
                let _ = late.write_all(QUERY).await;
                let read = tokio::time::timeout(Duration::from_secs(5), late.read(&mut prefix))
                    .await
                    .expect("a later connection was left pending");
                assert!(
                    !matches!(read, Ok(n) if n > 0),
                    "a later connection was answered"
                );
            },
        }

        drop(relay);
        tokio::time::timeout(Duration::from_secs(5), served)
            .await
            .expect("the DNS filter did not stop with the relay")
            .unwrap()
            .unwrap();
    }

    #[test]
    fn first_nameserver_skips_comments_and_unusable_entries() {
        let conf = "# nameserver 192.0.2.1\nsearch example.org\nnameserver \
                    fe80::1%eth0\nnameserver\t127.0.0.53\nnameserver 192.0.2.2\n";
        assert_eq!(first_nameserver(conf), Some("127.0.0.53".parse().unwrap()));
        assert_eq!(first_nameserver("search example.org\n"), None);
    }
}
