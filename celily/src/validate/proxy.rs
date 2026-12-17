use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use celily_lib::{AccessMode, Mount};

use super::{Forbidden, canonicalize_in_home};
use crate::util::is_under_or_eq;

/// Validate a proxy device's connect path against the proxy-specific
/// forbidden list and boundary rules.
///
/// The `connect` string must be in LXD/Incus format (e.g.
/// `unix:/run/user/1000/dbus-notifications.sock`). Only `unix:` sockets
/// are supported (no abstract sockets either).
///
/// Security rules (enforced in order):
///
/// 1. The connect string must start with `unix:`.
/// 2. The extracted path must canonicalize with [`canonicalize_in_home`].
/// 3. The canonical path must pass every entry in the proxy-forbidden list
/// 4. The canonical path must be under `$HOME` or the user's `$XDG_RUNTIME_DIR`
///    (defaulting to `/run/user/<uid>`).
/// 5. The canonical path must not be under a read-write mount of `mounts`.
///
/// LXD resolves the path again on every connection: hand it the canonical
/// path this returns, never `connect`. 5 keeps the sandbox from swapping the
/// socket for a symlink to another one during the session.
pub fn validate_proxy_connect(
    connect: &str,
    home: &Path,
    uid: u32,
    mounts: &[Mount],
) -> Result<PathBuf> {
    let path_str = connect
        .strip_prefix("unix:")
        .context("proxy connect must start with `unix:` (only Unix sockets are supported)")?;

    let canonical = canonicalize_in_home(Path::new(path_str), home)
        .with_context(|| format!("cannot resolve proxy socket {path_str}"))?;

    let runtime_dir_raw = PathBuf::from(
        std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| format!("/run/user/{uid}")),
    );
    let runtime_dir = runtime_dir_raw.canonicalize().unwrap_or(runtime_dir_raw);

    let forbidden = forbidden_sockets(home, &runtime_dir);
    for entry in &forbidden {
        entry
            .check(&canonical)
            .with_context(|| format!("cannot proxy socket {path_str}"))?;
    }

    if !is_under_or_eq(&canonical, home) && !is_under_or_eq(&canonical, &runtime_dir) {
        bail!(
            "proxy socket {path_str} is not under {} or {}",
            home.display(),
            runtime_dir.display(),
        );
    }

    let writable = mounts
        .iter()
        .find(|m| m.access == AccessMode::ReadWrite && is_under_or_eq(&canonical, &m.source));
    if let Some(mount) = writable {
        bail!(
            "proxy socket {path_str} is under the read-write mount {}: the sandbox could replace \
             it",
            mount.source.display(),
        );
    }

    Ok(canonical)
}

/// Sockets no proxy device may expose: secrets, session control, container
/// control. Missing paths are skipped.
fn forbidden_sockets(home: &Path, runtime_dir: &Path) -> Vec<Forbidden> {
    let mut list = Vec::new();

    // SSH: ~/.ssh whole, for agent sockets and ControlMaster sockets (an open
    // master is a session to its host, no credentials asked), whatever their
    // name. Then openssh's own user unit for the agent.
    // Ceiling: a ControlPath elsewhere ($XDG_RUNTIME_DIR/ssh-%C) is not
    // covered: its name is the user's choice.
    list.extend(Forbidden::under(home, ".ssh", "~/.ssh"));
    list.extend(Forbidden::under(
        runtime_dir,
        "ssh-agent.socket",
        "$XDG_RUNTIME_DIR/ssh-agent.socket",
    ));

    // Secrets/credential brokers under $XDG_RUNTIME_DIR.
    list.extend(Forbidden::under(
        runtime_dir,
        "gnupg",
        "$XDG_RUNTIME_DIR/gnupg",
    ));
    list.extend(Forbidden::under(
        runtime_dir,
        "keyring",
        "$XDG_RUNTIME_DIR/keyring",
    ));
    list.extend(Forbidden::under(runtime_dir, "rbw", "$XDG_RUNTIME_DIR/rbw"));
    list.extend(Forbidden::under(runtime_dir, "gcr", "$XDG_RUNTIME_DIR/gcr"));
    list.extend(Forbidden::under(
        runtime_dir,
        "p11-kit",
        "$XDG_RUNTIME_DIR/p11-kit",
    ));

    // Session-control and container control
    list.extend(Forbidden::under(
        runtime_dir,
        "systemd",
        "$XDG_RUNTIME_DIR/systemd",
    ));
    list.extend(Forbidden::under(
        runtime_dir,
        "podman",
        "$XDG_RUNTIME_DIR/podman",
    ));
    // Rootless docker: its socket runs anything on the host.
    list.extend(Forbidden::under(
        runtime_dir,
        "docker.sock",
        "$XDG_RUNTIME_DIR/docker.sock",
    ));

    // D-Bus session bus
    let bus_path = runtime_dir.join("bus");
    if let Ok(canon) = bus_path.canonicalize() {
        list.push(Forbidden::exact(canon, "$XDG_RUNTIME_DIR/bus"));
    }

    list
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_socket_is_canonical_and_not_under_a_writable_mount() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let run = home.join("run");
        std::fs::create_dir_all(&run).unwrap();
        let _listener = std::os::unix::net::UnixListener::bind(run.join("sock")).unwrap();
        let connect = format!("unix:{}/./run/sock", home.display());
        let mount = |access| Mount {
            source: run.clone(),
            target: PathBuf::from("/run/host"),
            access,
        };

        let socket = validate_proxy_connect(&connect, &home, 0, &[mount(AccessMode::ReadOnly)]);
        assert_eq!(socket.unwrap(), run.join("sock"));
        let err = validate_proxy_connect(&connect, &home, 0, &[mount(AccessMode::ReadWrite)])
            .unwrap_err();
        assert!(format!("{err:#}").contains("under the read-write mount"));
    }

    /// The real list: each entry refuses its socket.
    #[test]
    fn forbidden_sockets_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let tmp = tmp.path().canonicalize().unwrap();
        let under = |label| format!("path is under {label} (forbidden)");
        let cases = [
            ("home/.ssh/agent/s.1", Some(under("~/.ssh"))),
            ("home/.ssh/cm-0123abcd", Some(under("~/.ssh"))),
            (
                "run/ssh-agent.socket",
                Some(under("$XDG_RUNTIME_DIR/ssh-agent.socket")),
            ),
            (
                "run/gnupg/S.gpg-agent",
                Some(under("$XDG_RUNTIME_DIR/gnupg")),
            ),
            (
                "run/keyring/control",
                Some(under("$XDG_RUNTIME_DIR/keyring")),
            ),
            ("run/rbw/socket", Some(under("$XDG_RUNTIME_DIR/rbw"))),
            ("run/gcr/ssh", Some(under("$XDG_RUNTIME_DIR/gcr"))),
            (
                "run/p11-kit/pkcs11",
                Some(under("$XDG_RUNTIME_DIR/p11-kit")),
            ),
            (
                "run/systemd/private",
                Some(under("$XDG_RUNTIME_DIR/systemd")),
            ),
            (
                "run/podman/podman.sock",
                Some(under("$XDG_RUNTIME_DIR/podman")),
            ),
            (
                "run/docker.sock",
                Some(under("$XDG_RUNTIME_DIR/docker.sock")),
            ),
            (
                "run/bus",
                Some("$XDG_RUNTIME_DIR/bus is forbidden".to_owned()),
            ),
            ("run/pipewire-0", None),
        ];
        for (path, _) in &cases {
            let path = tmp.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
        let forbidden = forbidden_sockets(&tmp.join("home"), &tmp.join("run"));

        for (path, refused) in cases {
            let err = forbidden
                .iter()
                .find_map(|entry| entry.check(&tmp.join(path)).err());
            assert_eq!(err.map(|err| err.to_string()), refused, "{path}");
        }
    }
}
