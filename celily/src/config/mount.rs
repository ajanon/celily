use std::num::NonZeroUsize;
use std::path::PathBuf;

use serde::Deserialize;

/// A `[[mounts]]` entry: a host directory, file or unix socket, at `target`
/// in the instance. Its type is the one on disk, and the allowlist it must be
/// in follows from it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigMount {
    pub source: PathBuf,
    pub target: PathBuf,
    /// Sockets only: connections forwarded at once, at most
    /// [`MAX_CONNECTIONS`](crate::context::MAX_CONNECTIONS). Checked in
    /// `resolve_context`, which knows the type on disk.
    pub max_connections: Option<NonZeroUsize>,
}
