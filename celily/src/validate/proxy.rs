use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::{Forbidden, canonicalize_in_home};
use crate::util::is_under_or_eq;

/// Validate a proxy device's connect path against the forbidden list and
/// boundary rules.
///
/// The `connect` string must be in LXD/Incus format (e.g.
/// `unix:/run/user/1000/dbus-notifications.sock`). Only `unix:` sockets
/// are supported (no abstract sockets either).
///
/// Security rules (enforced in order):
///
/// 1. The connect string must start with `unix:`.
/// 2. The extracted path must canonicalize with [`canonicalize_in_home`].
/// 3. The canonical path must pass every entry in `forbidden`
///    ([`super::forbidden_paths`]).
/// 4. The canonical path must be under `home` or `runtime_dir` (both
///    canonical).
///
/// LXD resolves the path again on every connection: hand it the canonical
/// path this returns, never `connect`.
pub fn validate_proxy_connect(
    connect: &str,
    home: &Path,
    runtime_dir: &Path,
    forbidden: &[Forbidden],
) -> Result<PathBuf> {
    let path_str = connect
        .strip_prefix("unix:")
        .context("proxy connect must start with `unix:` (only Unix sockets are supported)")?;

    let canonical = canonicalize_in_home(Path::new(path_str), home)
        .with_context(|| format!("cannot resolve proxy socket {path_str}"))?;

    for entry in forbidden {
        entry
            .check(&canonical)
            .with_context(|| format!("cannot proxy socket {path_str}"))?;
    }

    if !is_under_or_eq(&canonical, home) && !is_under_or_eq(&canonical, runtime_dir) {
        bail!(
            "proxy socket {path_str} is not under {} or {}",
            home.display(),
            runtime_dir.display(),
        );
    }

    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_socket_is_canonical() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let run = home.join("run");
        std::fs::create_dir_all(&run).unwrap();
        let _listener = std::os::unix::net::UnixListener::bind(run.join("sock")).unwrap();
        let connect = format!("unix:{}/./run/sock", home.display());

        let socket = validate_proxy_connect(&connect, &home, &run, &[]);
        assert_eq!(socket.unwrap(), run.join("sock"));
    }
}
