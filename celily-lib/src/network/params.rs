use std::net::SocketAddr;

use bon::Builder;

use super::rule::NetworkRule;

/// Network isolation parameters for an environment.
#[derive(Debug, Clone, Builder)]
pub struct NetworkParams {
    /// Allowed hosts and paths. Default-deny: anything not matched
    /// by a rule is blocked.
    #[builder(default)]
    pub allow: Vec<NetworkRule>,
    /// Where allowed DNS queries are resolved. `None`: the first
    /// nameserver of the host's `/etc/resolv.conf`, port 53.
    pub dns_upstream: Option<SocketAddr>,
}
