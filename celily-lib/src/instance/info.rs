//! What the instance is told about itself: `/run/celily/info.json`, written
//! when the caller asks for it.
//!
//! A description, never the boundary: the proxy enforces the rules whatever
//! the file says. It holds what a client in the instance can use, and nothing
//! a client could not use: no secret names, no header values (static headers
//! can be tokens too), no host paths.

use serde::Serialize;

use crate::network::{DEFAULT_METHODS, HttpScheme, NetworkRule};

/// The document written to [`super::initialized::INFO_PATH`].
#[derive(Debug, Serialize)]
pub(crate) struct SandboxInfo<'a> {
    pub(crate) network: NetworkInfo<'a>,
}

#[derive(Debug, Serialize)]
pub(crate) struct NetworkInfo<'a> {
    /// The proxy the instance's clients go through.
    pub(crate) proxy: String,
    /// In match order: the first matching rule wins.
    pub(crate) allow: Vec<RuleInfo<'a>>,
}

/// An allow rule as the instance sees it: every default spelled out.
#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct RuleInfo<'a> {
    scheme: &'static str,
    host: &'a str,
    ports: &'a [u16],
    /// `["/"]` for every path.
    path_prefixes: Vec<&'a str>,
    methods: Vec<&'a str>,
    /// Whether the proxy adds credentials to matching requests: the client
    /// sends none.
    auth: bool,
    quota: Option<QuotaInfo>,
}

#[derive(Debug, PartialEq, Serialize)]
struct QuotaInfo {
    max_requests: u64,
    window_secs: u64,
}

impl<'a> RuleInfo<'a> {
    pub(crate) fn new(rule: &'a NetworkRule) -> Self {
        let NetworkRule::Http {
            scheme,
            host,
            ports,
            path_prefixes,
            auth,
            headers: _,
            methods,
            quota,
        } = rule;
        Self {
            scheme: match scheme {
                HttpScheme::Http => "http",
                HttpScheme::Https => "https",
            },
            host,
            ports,
            path_prefixes: path_prefixes
                .as_deref()
                .map_or_else(|| vec!["/"], |p| p.iter().map(String::as_str).collect()),
            methods: methods.as_deref().map_or_else(
                || DEFAULT_METHODS.to_vec(),
                |m| m.iter().map(String::as_str).collect(),
            ),
            auth: auth.is_some(),
            quota: quota.as_ref().map(|q| QuotaInfo {
                max_requests: q.max_requests,
                window_secs: q.window.as_secs(),
            }),
        }
    }
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::Duration;

    use super::*;
    use crate::network::{AuthConfig, QuotaConfig};

    fn rule(auth: Option<AuthConfig>, headers: HashMap<String, String>) -> NetworkRule {
        NetworkRule::Http {
            scheme: HttpScheme::Https,
            host: "api.example.com".into(),
            ports: vec![443],
            path_prefixes: Some(vec!["/v1".into()]),
            auth,
            headers,
            methods: Some(vec!["POST".into()]),
            quota: Some(QuotaConfig {
                max_requests: 10,
                window: Duration::from_secs(60),
            }),
        }
    }

    /// The secret's name, the header names and every header value stay out.
    #[test]
    fn rules_leave_secrets_and_headers_out() {
        let auth = AuthConfig {
            secret: "SECRET-NAME".into(),
            header: "AUTH-HEADER".into(),
            prefix: Some("PREFIX ".into()),
        };
        let headers = HashMap::from([("STATIC-HEADER".into(), "STATIC-VALUE".into())]);
        let rule = rule(Some(auth), headers);
        let info = SandboxInfo {
            network: NetworkInfo {
                proxy: "http://127.0.0.1:34975".into(),
                allow: vec![RuleInfo::new(&rule)],
            },
        };

        let json = serde_json::to_string(&info).unwrap();
        assert_eq!(
            json,
            concat!(
                r#"{"network":{"proxy":"http://127.0.0.1:34975","allow":[{"#,
                r#""scheme":"https","host":"api.example.com","ports":[443],"#,
                r#""path_prefixes":["/v1"],"methods":["POST"],"auth":true,"#,
                r#""quota":{"max_requests":10,"window_secs":60}}]}}"#,
            )
        );
    }

    #[test]
    fn defaults_are_spelled_out() {
        let rule = NetworkRule::Http {
            scheme: HttpScheme::Http,
            host: "a.example".into(),
            ports: vec![80],
            path_prefixes: None,
            auth: None,
            headers: HashMap::new(),
            methods: None,
            quota: None,
        };
        let info = RuleInfo::new(&rule);
        assert_eq!(info.scheme, "http");
        assert_eq!(info.path_prefixes, ["/"]);
        assert_eq!(info.methods, ["GET", "HEAD"]);
        assert!(!info.auth);
        assert_eq!(info.quota, None);
    }
}
