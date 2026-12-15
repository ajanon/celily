//! In-process proxelar: the HTTP forward proxy and the DNS filter of one
//! instance.
//!
//! Both run as tasks on the caller's tokio runtime, serving unix sockets in a
//! directory mounted into the instance, where relays pass them the guest's
//! connections and queries. The HTTP proxy serves every connection to its
//! socket, the DNS filter (with `DNS` on) the first connection to its own.
//! The CA is generated in a private directory under `$XDG_RUNTIME_DIR`
//! before the proxy starts: its certificate goes into the instance, its key
//! stays on the host. The sockets directory is in there too.
//! [`ProxelarGuard`] stops both tasks and removes the private directory on
//! drop.

use std::collections::HashMap;
use std::fs::Permissions;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::{env, fs, future, io};

use proxyapi::ca::Ssl;
use proxyapi::{DnsConfig, Proxy, ProxyConfig, ProxyMode, UpstreamTlsConfig};
use tokio::net::UnixListener;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use super::DNS;
use super::dns_handler::CelilyDnsHandler;
use super::handler::CelilyHandler;
use super::rule::NetworkRule;
use crate::CleanupDir;

/// The DNS relay's socket, in the sockets directory.
pub(crate) const DNS_SOCKET: &str = "dns.sock";

/// The HTTP relay's socket, in the sockets directory.
pub(crate) const HTTP_SOCKET: &str = "http.sock";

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

    /// A required environment variable is not set.
    #[error("environment variable {var} is not set")]
    MissingEnv { var: &'static str },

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

/// RAII guard for the in-process proxelar of one instance.
///
/// Dropping it aborts the HTTP proxy and DNS filter tasks (their listeners
/// close; open connections end with the instance) and then removes the
/// private directory.
pub struct ProxelarGuard {
    /// The directory of sockets to mount into the instance, read-only.
    pub(crate) sockets_dir: PathBuf,
    http: JoinHandle<()>,
    /// The DNS filter, with DNS on.
    dns: Option<JoinHandle<()>>,
    _ca_dir: CleanupDir,
}

impl ProxelarGuard {
    /// Start the HTTP proxy, enforcing `rules`, and with DNS on, the DNS
    /// filter with the same `rules`. Allowed DNS queries go to
    /// `dns_upstream`, or to the host's first nameserver without one.
    ///
    /// Returns with the sockets bound, and the PEM-encoded CA certificate
    /// the instance must trust. Connections wait in the backlog until the
    /// tasks accept them; a task that fails logs it.
    pub(crate) async fn start(
        rules: Vec<NetworkRule>,
        auth_secrets: HashMap<String, String>,
        dns_upstream: Option<SocketAddr>,
    ) -> Result<(Self, String), ProxelarError> {
        // proxelar builds its TLS servers with the process-wide rustls
        // provider. rustls picks none by itself when both ring and
        // aws-lc-rs are compiled in, which they are here. An error means
        // one is installed already.
        let _ = rustls::crypto::ring::default_provider().install_default();

        let dns_upstream = match dns_upstream {
            _ if !DNS => None,
            Some(addr) => Some(addr),
            None => Some(SocketAddr::new(host_nameserver()?, 53)),
        };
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
        // a socket for a symbolic link.
        let sockets_dir = ca_dir.join("sockets");
        let context = |e| ProxelarError::io_ctx("listening for the relays", e);
        fs::create_dir(&sockets_dir).map_err(context)?;
        fs::set_permissions(&sockets_dir, Permissions::from_mode(0o755)).map_err(context)?;
        let bind = |name: &str| -> io::Result<UnixListener> {
            let path = sockets_dir.join(name);
            let listener = UnixListener::bind(&path)?;
            fs::set_permissions(&path, Permissions::from_mode(0o666))?;
            Ok(listener)
        };
        let http_listener = bind(HTTP_SOCKET).map_err(context)?;
        let dns = match dns_upstream {
            Some(upstream) => Some((upstream, bind(DNS_SOCKET).map_err(context)?)),
            None => None,
        };

        info!(dir = %ca_dir.display(), ?dns_upstream, "starting proxelar");

        let http_proxy = Proxy::new(proxy_config(ProxyMode::Forward, &ca_dir));
        let http_handler = CelilyHandler::new(rules.clone(), auth_secrets);
        let http = tokio::spawn(async move {
            let served =
                http_proxy.serve_with_handler(http_listener, http_handler, future::pending());
            if let Err(error) = served.await {
                warn!(%error, "the HTTP proxy failed: HTTP no longer works in the instance");
            }
        });
        let dns = dns.map(|(upstream, listener)| {
            let dns_filter = DnsFilter::new(upstream, &rules, ca_dir);
            tokio::spawn(async move {
                if let Err(error) = dns_filter.serve_first(listener).await {
                    warn!(%error, "the DNS relay connection failed");
                }
            })
        });

        let guard = Self {
            sockets_dir,
            http,
            dns,
            _ca_dir: ca_dir_guard,
        };
        Ok((guard, ca_cert))
    }
}

impl Drop for ProxelarGuard {
    fn drop(&mut self) {
        info!("stopping proxelar");
        self.http.abort();
        if let Some(dns) = &self.dns {
            dns.abort();
        }
    }
}

/// celily's DNS filter: the queries of the instance, from its DNS relay.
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

    /// Serve the first connection to `listener`, the DNS relay's, until the
    /// relay closes it: queries framed as over TCP (RFC 1035 4.2.2). The
    /// listener is closed on accept: no later connection is served.
    pub(crate) async fn serve_first(self, listener: UnixListener) -> Result<(), proxyapi::Error> {
        let (stream, _) = listener.accept().await?;
        drop(listener);
        let config = proxy_config(
            ProxyMode::Dns {
                config: DnsConfig::new(self.upstream),
            },
            &self.ca_dir,
        );
        Proxy::new(config)
            .serve_connection_with_dns_handler(stream, self.handler, future::pending())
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

fn proxy_config(mode: ProxyMode, ca_dir: &Path) -> ProxyConfig {
    // Nothing reads the events: with the receiver dropped, every send
    // fails at once instead of filling the channel.
    let (event_tx, _) = mpsc::channel(1);
    ProxyConfig {
        // Ignored: the listeners and the connection are celily's.
        addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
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
    use std::time::Duration;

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
