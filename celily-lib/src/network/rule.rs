use std::collections::HashMap;
use std::time::Duration;

/// A request quota tied to an HTTP allow rule.
///
/// When present on an allow rule, requests matching that rule are
/// counted against the quota. Quotas use fixed time buckets aligned
/// to wall clock -- the counter resets when the bucket rolls over.
#[derive(Debug, Clone)]
pub struct QuotaConfig {
    /// Maximum number of HTTP requests allowed in the time window.
    pub max_requests: u64,

    /// Time window duration: a whole number of seconds, at least one.
    pub window: Duration,
}

/// Authentication configuration for header injection on allowed hosts.
///
/// Secrets are resolved from `rbw` at startup and routed to the proxy
/// only - they never appear as environment variables in the container.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthConfig {
    /// Name of an `rbw` item to resolve.
    pub secret: String,

    /// HTTP header name to inject (e.g. `Authorization`, `x-api-key`).
    pub header: String,

    /// Optional prefix prepended to the resolved secret value.
    /// For `Authorization: Bearer <key>`, set `prefix = "Bearer "`.
    #[serde(default)]
    pub prefix: Option<String>,
}

/// The scheme of the requests an HTTP rule allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpScheme {
    /// Plain HTTP: the request, auth header included, crosses the network
    /// from the host unencrypted.
    Http,
    /// HTTPS: TLS from the instance to the proxy (intercepted with the
    /// instance's CA), and verified TLS from the proxy to the host.
    Https,
}

impl HttpScheme {
    /// The port of a URL with this scheme and none given: 80 or 443.
    #[must_use]
    pub fn default_port(self) -> u16 {
        match self {
            Self::Http => 80,
            Self::Https => 443,
        }
    }
}

/// A single network isolation rule.
///
/// Rules are checked in config-file order; first match wins. Anything
/// not matched by a rule is blocked (default-deny).
#[derive(Debug, Clone)]
pub enum NetworkRule {
    /// An HTTP or HTTPS host with optional path prefix, method
    /// restriction, auth injection, and static headers.
    /// All traffic to this host goes through the MITM proxy.
    Http {
        /// Only requests of this scheme match the rule.
        scheme: HttpScheme,
        host: String,
        /// Only requests to one of these ports match the rule. A request
        /// without a port is to the default port of its scheme.
        ports: Vec<u16>,
        /// Path prefixes the request path must start with. When absent,
        /// all paths match. When present, the path must also be free of
        /// anything a server could resolve outside the prefix (dot
        /// segments, double encoding); an empty list matches none.
        path_prefixes: Option<Vec<String>>,
        auth: Option<AuthConfig>,
        /// Static HTTP headers to inject on matching requests.
        /// Plain key-value pairs (no secret resolution).
        headers: HashMap<String, String>,
        /// Allowed HTTP methods (e.g. `["GET", "HEAD"]`).
        /// When absent, only `GET` and `HEAD` are allowed.
        /// When present, only listed methods match the rule.
        methods: Option<Vec<String>>,
        /// Optional request quota tied to this allow rule.
        /// When present, requests matching this rule are counted
        /// against the quota. Exceeded quotas return HTTP 429.
        quota: Option<QuotaConfig>,
    },
}
