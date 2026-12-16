use bon::Builder;

use super::rule::NetworkRule;

/// Network isolation parameters for an environment.
#[derive(Debug, Clone, Builder)]
pub struct NetworkParams {
    /// Allowed hosts and paths. Default-deny: anything not matched
    /// by a rule is blocked.
    #[builder(default)]
    pub allow: Vec<NetworkRule>,
}
