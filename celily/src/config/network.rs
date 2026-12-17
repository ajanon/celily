use std::collections::HashMap;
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
        let path_prefixes = Self::path_prefixes(&host, path_prefixes)?;
        // `methods = []` would never match: leaving the key out is the way to
        // get the default.
        if methods.as_ref().is_some_and(Vec::is_empty) {
            return Err(ConfigError::Validation(format!(
                "allow rule for {host}: methods is empty (leave it out for the default)"
            )));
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

    /// The library's prefixes: `None` for every path.
    ///
    /// Every rule names its paths: the other keys default to the narrow
    /// choice, and a whole host (with `auth`, every endpoint it has) is a
    /// choice to write down. `["/"]` is every path and nothing else: no path
    /// leaves `/`, so the dot-segment check would only refuse legitimate ones.
    fn path_prefixes(
        host: &str,
        path_prefixes: Option<Vec<String>>,
    ) -> Result<Option<Vec<String>>, ConfigError> {
        let invalid =
            |why: String| ConfigError::Validation(format!("allow rule for {host}: {why}"));
        let every_path = "([\"/\"] allows every path)";
        let path_prefixes = path_prefixes
            .ok_or_else(|| invalid(format!("path_prefixes is missing {every_path}")))?;
        if path_prefixes.is_empty() {
            return Err(invalid(format!("path_prefixes is empty {every_path}")));
        }
        // A request path starts with `/`: any other prefix never matches.
        if let Some(prefix) = path_prefixes.iter().find(|p| !p.starts_with('/')) {
            return Err(invalid(format!(
                "path prefix {prefix:?} does not start with `/`"
            )));
        }
        Ok((!path_prefixes.iter().any(|p| p == "/")).then_some(path_prefixes))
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
        // The counter keeps whole seconds: anything else would shrink.
        if self.window.as_secs() == 0 || self.window.subsec_nanos() != 0 {
            return Err(ConfigError::Validation(
                "window must be a whole number of seconds, at least 1s".into(),
            ));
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
path_prefixes = ["/"]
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
path_prefixes = ["/"]
quota = { max_requests = 0, window = "1h" }
"#;
        let nc: NetworkConfig = toml::from_str(toml).unwrap();
        let rule = nc.allow.into_iter().next().unwrap();
        let err = rule.into_library().unwrap_err();
        assert!(err.to_string().contains("max_requests must be > 0"));
    }

    #[test]
    fn quota_windows_are_whole_seconds() {
        let window = |window: &str| {
            let toml = format!(
                "[[allow]]\ntype = \"http\"\nhost = \"a\"\npath_prefixes = [\"/\"]\nquota = {{ \
                 max_requests = 1, window = \"{window}\" }}\n"
            );
            let nc: NetworkConfig = toml::from_str(&toml).unwrap();
            let rule = nc.allow.into_iter().next().unwrap().into_library();
            rule.map(|NetworkRule::Http { quota, .. }| quota.unwrap().window)
                .map_err(|e| e.to_string())
        };
        assert_eq!(window("1s"), Ok(Duration::from_secs(1)));
        assert_eq!(window("1.5h"), Ok(Duration::from_mins(90)));
        for window in [window("500ms"), window("1.5s"), window("0s")] {
            let err = window.unwrap_err();
            assert!(
                err.contains("window must be a whole number of seconds"),
                "{err}"
            );
        }
    }

    #[test]
    fn http_and_https_types_set_the_scheme() {
        for (kind, expected) in [("http", HttpScheme::Http), ("https", HttpScheme::Https)] {
            let toml = format!(
                "[[allow]]\ntype = \"{kind}\"\nhost = \"a.example\"\npath_prefixes = [\"/\"]\n"
            );
            let nc: NetworkConfig = toml::from_str(&toml).unwrap();
            let rule = nc.allow.into_iter().next().unwrap().into_library().unwrap();
            let NetworkRule::Http { scheme, .. } = rule;
            assert_eq!(scheme, expected);
        }
        let toml = "[[allow]]\ntype = \"https\"\nhost = \"a.example\"\nport = 1\n";
        let err = toml::from_str::<NetworkConfig>(toml).unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
    }

    #[test]
    fn ports_default_to_the_scheme_port() {
        let ports = |rule: &str| {
            let toml = format!("[[allow]]\n{rule}\npath_prefixes = [\"/\"]\n");
            let nc: NetworkConfig = toml::from_str(&toml).unwrap();
            let rule = nc.allow.into_iter().next().unwrap().into_library();
            rule.map(|NetworkRule::Http { ports, .. }| ports)
                .map_err(|e| e.to_string())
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

    /// `keys` (TOML) in an `http` rule for `a.example`, converted.
    fn http_rule(keys: &str) -> Result<NetworkRule, String> {
        let toml = format!("[[allow]]\ntype = \"http\"\nhost = \"a.example\"\n{keys}\n");
        let nc: NetworkConfig = toml::from_str(&toml).unwrap();
        let rule = nc.allow.into_iter().next().unwrap();
        rule.into_library().map_err(|e| e.to_string())
    }

    #[test]
    fn rejects_empty_lists() {
        for (keys, key) in [
            ("path_prefixes = []", "path_prefixes"),
            ("path_prefixes = [\"/\"]\nmethods = []", "methods"),
            ("path_prefixes = [\"/\"]\nports = []", "ports"),
        ] {
            let err = http_rule(keys).unwrap_err();
            assert!(err.contains(&format!("a.example: {key} is empty")), "{err}");
        }
    }

    #[test]
    fn path_prefixes_are_required_and_slash_is_every_path() {
        let prefixes = |keys: &str| {
            http_rule(keys).map(|NetworkRule::Http { path_prefixes, .. }| path_prefixes)
        };
        assert_eq!(prefixes("path_prefixes = [\"/\"]"), Ok(None));
        assert_eq!(prefixes("path_prefixes = [\"/v1\", \"/\"]"), Ok(None));
        let v1 = Some(vec!["/v1".to_owned()]);
        assert_eq!(prefixes("path_prefixes = [\"/v1\"]"), Ok(v1));
        let err = prefixes("").unwrap_err();
        assert!(err.contains("a.example: path_prefixes is missing"), "{err}");
        for prefix in ["v1", ""] {
            let err = prefixes(&format!("path_prefixes = [\"/v1\", \"{prefix}\"]")).unwrap_err();
            let expected = format!("path prefix {prefix:?} does not start with `/`");
            assert!(err.contains(&expected), "{err}");
        }
    }
}
