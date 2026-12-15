//! RAII guard for a per-instance LXD network ACL.
//!
//! The ACL has no rule: attached to the bridge with a default `reject`
//! action, it rejects all egress.

use std::sync::Arc;

use tracing::{error, info};

use super::LxcBackend;
use crate::command::CommandError;

/// RAII guard for an LXD-managed network ACL.
///
/// Created via [`create`](Self::create). The ACL is destroyed on drop
/// unless `keep` is `true`.
pub(crate) struct NetworkAcl {
    pub(crate) name: String,
    lxd: Arc<LxcBackend>,
    keep: bool,
}

impl NetworkAcl {
    /// Create a new, empty network ACL.
    pub(crate) async fn create(
        lxd: Arc<LxcBackend>,
        name: &str,
        keep: bool,
    ) -> Result<Self, CommandError> {
        let name = name.to_string();
        lxd.create_acl(&name).await?;
        info!(acl = %name, "created network ACL");
        Ok(Self { name, lxd, keep })
    }
}

impl Drop for NetworkAcl {
    fn drop(&mut self) {
        if self.keep {
            info!(acl = %self.name, "keeping network ACL");
            return;
        }
        info!(acl = %self.name, "destroying network ACL");
        if let Err(e) = self.lxd.delete_acl(&self.name) {
            error!(acl = %self.name, error = %e, "failed to delete ACL");
        }
    }
}
