use std::num::NonZeroUsize;
use std::path::PathBuf;

/// Access mode for a storage volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccessMode {
    /// Read-only access (the default).
    #[default]
    ReadOnly,
    /// Read-write access.
    ReadWrite,
}

/// A host path bind-mounted into the instance, always read-only: the
/// sandbox writes nothing to the host filesystem.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mount {
    pub source: PathBuf,
    pub target: PathBuf,
}

/// A host unix socket, reachable in the instance at `target`: celily
/// connects to `source` for each connection made there, and passes bytes,
/// never file descriptors.
#[derive(Debug, Clone)]
pub struct SocketMount {
    pub source: PathBuf,
    pub target: PathBuf,
    /// Connections forwarded at once. Past it, new ones are closed as they
    /// come: each costs celily two file descriptors, and the host service a
    /// client.
    pub max_connections: NonZeroUsize,
}
