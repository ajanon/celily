use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::Duration;

use celily_lib::{AuthConfig, HttpScheme, NetworkRule, QuotaConfig};
use merge::Merge;
use serde::Deserialize;

use super::ConfigError;

/// Network isolation configuration (config-file representation).
///
/// Holds raw deserialized types. Call [`ConfigNetworkRule::into_library`]
/// to validate and convert to the library's [`NetworkRule`].
#[derive(Debug, Default, Clone, Deserialize, Merge)]
#[serde(default, deny_unknown_fields)]
#[merge(strategy = super::merge_strategy::overwrite_some)]
pub struct NetworkConfig {
    /// Allowed hosts/paths. Default-deny: anything not matched is
    /// blocked with HTTP 403.
    #[merge(strategy = ::merge::vec::append)]
    pub allow: Vec<ConfigNetworkRule>,
    /// Where allowed DNS queries are resolved, port included. Default: the
    /// first nameserver of the host's `/etc/resolv.conf`, port 53.
    pub dns_upstream: Option<SocketAddr>,
}

/// Config-file representation of a single network isolation rule.
///
/// Mirrors [`NetworkRule`] but uses [`ConfigQuotaConfig`] for the
/// quota field (raw string window, validated on conversion).
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
pub enum ConfigNetworkRule {
    #[serde(rename = "http")]
    Http(ConfigHttpRule),

    #[serde(rename = "https")]
    Https(ConfigHttpRule),

    #[serde(rename = "tcp")]
    Tcp {
        host: std::net::IpAddr,
        ports: Vec<u16>,
    },
}

/// The keys of an `http` or `https` rule.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigHttpRule {
    host: String,
    #[serde(default)]
    ports: Option<Vec<u16>>,
    #[serde(default)]
    path_prefixes: Option<Vec<String>>,
    #[serde(default)]
    auth: Option<AuthConfig>,
    #[serde(default)]
    headers: HashMap<String, String>,
    #[serde(default)]
    methods: Option<Vec<String>>,
    #[serde(default)]
    quota: Option<ConfigQuotaConfig>,
}

impl ConfigNetworkRule {
    /// Validate and convert to a library [`NetworkRule`].
    pub fn into_library(self) -> Result<NetworkRule, ConfigError> {
        match self {
            Self::Http(rule) => rule.into_library(HttpScheme::Http),
            Self::Https(rule) => rule.into_library(HttpScheme::Https),
            Self::Tcp { host, ports } => Ok(NetworkRule::Tcp { host, ports }),
        }
    }
}

impl ConfigHttpRule {
    fn into_library(self, scheme: HttpScheme) -> Result<NetworkRule, ConfigError> {
        let Self {
            host,
            ports,
            path_prefixes,
            auth,
            headers,
            methods,
            quota,
        } = self;
        // `path_prefixes = []` reads as "no path" but would allow all of
        // them, `methods = []` would never match: leaving the key out is the
        // way to get the default.
        for (key, list) in [("path_prefixes", &path_prefixes), ("methods", &methods)] {
            if list.as_ref().is_some_and(Vec::is_empty) {
                return Err(ConfigError::Validation(format!(
                    "allow rule for {host}: {key} is empty (leave it out for the default)"
                )));
            }
        }
        if ports.as_ref().is_some_and(Vec::is_empty) {
            return Err(ConfigError::Validation(format!(
                "allow rule for {host}: ports is empty (leave it out for the default)"
            )));
        }
        // `host:port` would never match: the port is not part of the host
        // a request is matched on. A bracketed IPv6 literal has colons.
        if host.contains(':') && !host.ends_with(']') {
            return Err(ConfigError::Validation(format!(
                "allow rule for {host}: host has a port, list it in `ports` instead"
            )));
        }
        let quota = quota.map(ConfigQuotaConfig::into_library).transpose()?;
        Ok(NetworkRule::Http {
            scheme,
            ports: ports.unwrap_or_else(|| vec![scheme.default_port()]),
            host,
            path_prefixes,
            auth,
            headers,
            methods,
            quota,
        })
    }
}

/// Config-file representation of [`QuotaConfig`].
///
/// The `window` field accepts human-readable duration strings like
/// `"1h"`, `"30m"`, `"86400s"`, `"7d"`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigQuotaConfig {
    pub max_requests: u64,
    #[serde(deserialize_with = "deserialize_window_duration")]
    pub window: Duration,
}

/// Serde deserializer for the quota window field. Delegates to
/// [`humantime::parse_duration`] for human-readable duration strings.
fn deserialize_window_duration<'de, D>(d: D) -> Result<Duration, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(d)?;
    humantime::parse_duration(&s).map_err(serde::de::Error::custom)
}

impl ConfigQuotaConfig {
    /// Validate and convert to a library [`QuotaConfig`].
    pub fn into_library(self) -> Result<QuotaConfig, ConfigError> {
        if self.max_requests == 0 {
            return Err(ConfigError::Validation("max_requests must be > 0".into()));
        }
        Ok(QuotaConfig {
            max_requests: self.max_requests,
            window: self.window,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- ConfigNetworkRule deserialization ---

    #[test]
    fn deserialize_quota_on_allow_rule() {
        let toml = r#"
[[allow]]
type = "http"
host = "api.example.com"
quota = { max_requests = 1000, window = "1h" }
"#;
        let nc: NetworkConfig = toml::from_str(toml).unwrap();
        let rule = nc.allow.into_iter().next().unwrap();
        let lib_rule = rule.into_library().unwrap();
        if let NetworkRule::Http {
            host,
            quota: Some(q),
            ..
        } = lib_rule
        {
            assert_eq!(host, "api.example.com");
            assert_eq!(q.max_requests, 1000);
            assert_eq!(q.window, Duration::from_secs(3600));
        } else {
            panic!("expected Http rule with quota");
        }
    }

    #[test]
    fn deserialize_rejects_zero_max_requests() {
        let toml = r#"
[[allow]]
type = "http"
host = "api.example.com"
quota = { max_requests = 0, window = "1h" }
"#;
        let nc: NetworkConfig = toml::from_str(toml).unwrap();
        let rule = nc.allow.into_iter().next().unwrap();
        let err = rule.into_library().unwrap_err();
        assert!(err.to_string().contains("max_requests must be > 0"));
    }

    #[test]
    fn http_and_https_types_set_the_scheme() {
        for (kind, expected) in [("http", HttpScheme::Http), ("https", HttpScheme::Https)] {
            let toml = format!("[[allow]]\ntype = \"{kind}\"\nhost = \"a.example\"\n");
            let nc: NetworkConfig = toml::from_str(&toml).unwrap();
            let rule = nc.allow.into_iter().next().unwrap().into_library().unwrap();
            let NetworkRule::Http { scheme, .. } = rule else {
                panic!("expected an HTTP rule");
            };
            assert_eq!(scheme, expected);
        }
        let toml = "[[allow]]\ntype = \"https\"\nhost = \"a.example\"\nport = 1\n";
        let err = toml::from_str::<NetworkConfig>(toml).unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
    }

    #[test]
    fn ports_default_to_the_scheme_port() {
        let ports = |rule: &str| {
            let nc: NetworkConfig = toml::from_str(&format!("[[allow]]\n{rule}\n")).unwrap();
            let rule = nc.allow.into_iter().next().unwrap().into_library();
            match rule {
                Ok(NetworkRule::Http { ports, .. }) => Ok(ports),
                Ok(_) => panic!("expected an HTTP rule"),
                Err(e) => Err(e.to_string()),
            }
        };
        assert_eq!(ports("type = \"https\"\nhost = \"a\""), Ok(vec![443]));
        assert_eq!(ports("type = \"http\"\nhost = \"a\""), Ok(vec![80]));
        let rule = "type = \"http\"\nhost = \"a\"\nports = [80, 8080]";
        assert_eq!(ports(rule), Ok(vec![80, 8080]));
        let rule = "type = \"https\"\nhost = \"[fd00::1]\"";
        assert_eq!(ports(rule), Ok(vec![443]));
        let err = ports("type = \"https\"\nhost = \"a:8443\"").unwrap_err();
        assert!(err.contains("host has a port"), "{err}");
    }

    #[test]
    fn rejects_empty_lists() {
        for key in ["path_prefixes", "methods", "ports"] {
            let toml = format!("[[allow]]\ntype = \"http\"\nhost = \"a.example\"\n{key} = []\n");
            let nc: NetworkConfig = toml::from_str(&toml).unwrap();
            let rule = nc.allow.into_iter().next().unwrap();
            let err = rule.into_library().unwrap_err().to_string();
            assert!(err.contains(&format!("a.example: {key} is empty")), "{err}");
        }
    }

    #[test]
    fn deserialize_tcp_valid_ip() {
        let toml = r#"
[[allow]]
type = "tcp"
host = "10.0.0.5"
ports = [22, 8443]
"#;
        let nc: NetworkConfig = toml::from_str(toml).unwrap();
        let rule = nc.allow.into_iter().next().unwrap();
        let lib_rule = rule.into_library().unwrap();
        if let NetworkRule::Tcp { host, ports } = lib_rule {
            assert_eq!(host, "10.0.0.5".parse::<std::net::IpAddr>().unwrap());
            assert_eq!(ports, vec![22, 8443]);
        } else {
            panic!("expected Tcp rule");
        }
    }

    #[test]
    fn deserialize_tcp_rejects_hostname() {
        let toml = r#"
[[allow]]
type = "tcp"
host = "api.example.com"
ports = [443]
"#;
        let err = toml::from_str::<NetworkConfig>(toml).unwrap_err();
        assert!(err.to_string().contains("IP address") || err.to_string().contains("invalid IP"));
    }

    #[test]
    fn deserialize_tcp_valid_ipv6() {
        let toml = r#"
[[allow]]
type = "tcp"
host = "::1"
ports = [22]
"#;
        let nc: NetworkConfig = toml::from_str(toml).unwrap();
        let rule = nc.allow.into_iter().next().unwrap();
        let lib_rule = rule.into_library().unwrap();
        if let NetworkRule::Tcp { host, .. } = lib_rule {
            assert_eq!(host, "::1".parse::<std::net::IpAddr>().unwrap());
        } else {
            panic!("expected Tcp rule");
        }
    }
}
