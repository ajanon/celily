use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::{Forbidden, canonicalize_in_home};
use crate::util::is_under_or_eq;

/// Paths no mount may expose and no proxied socket may lead to, whatever the
/// allowlists say: one list for both, so a socket under `~/.gnupg` is caught
/// like a file there. `home` and `runtime_dir` are canonical. Missing paths
/// are skipped: no `~/.ssh`, nothing to protect.
pub fn forbidden_paths(
    home: &Path,
    config_dir: &Path,
    runtime_dir: &Path,
) -> Result<Vec<Forbidden>> {
    let config = config_dir.canonicalize().with_context(|| {
        format!(
            "cannot canonicalize config directory {}",
            config_dir.display()
        )
    })?;
    let mut forbidden = vec![
        Forbidden::exact(home.to_path_buf(), "$HOME"),
        Forbidden::exact(config.clone(), "~/.config"),
    ];
    if let Ok(local) = home.join(".local").canonicalize() {
        if let Ok(local_share) = local.join("share").canonicalize() {
            forbidden.push(Forbidden::exact(local_share, "~/.local/share"));
        }
        forbidden.push(Forbidden::exact(local, "~/.local"));
    }
    forbidden.extend(Forbidden::under(&config, "celily", "~/.config/celily"));
    // SSH: ~/.ssh whole, for keys, agent sockets and ControlMaster sockets
    // (an open master is a session to its host, no credentials asked),
    // whatever their name. Ceiling: a ControlPath elsewhere
    // ($XDG_RUNTIME_DIR/ssh-%C) is not covered: its name is the user's choice.
    forbidden.extend(Forbidden::under(home, ".ssh", "~/.ssh"));
    // gpg-agent's sockets live here without a usable $XDG_RUNTIME_DIR.
    forbidden.extend(Forbidden::under(home, ".gnupg", "~/.gnupg"));
    forbidden.extend(Forbidden::under(
        home,
        ".local/share/keyrings",
        "~/.local/share/keyrings",
    ));
    forbidden.extend(forbidden_in_runtime_dir(runtime_dir));
    Ok(forbidden)
}

/// Sockets under `$XDG_RUNTIME_DIR`: secrets, session control, container
/// control.
fn forbidden_in_runtime_dir(runtime_dir: &Path) -> Vec<Forbidden> {
    let mut list = Vec::new();
    // openssh's own user unit for the agent.
    list.extend(Forbidden::under(
        runtime_dir,
        "ssh-agent.socket",
        "$XDG_RUNTIME_DIR/ssh-agent.socket",
    ));

    // Secrets/credential brokers.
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

/// A mount source that passed [`validate_mount_source`], canonical, with what
/// its type on disk makes of it. The type is read once, there: checking it
/// again could find another one than the one validated.
#[derive(Debug, PartialEq, Eq)]
pub enum ValidatedSource {
    /// A directory or a file: bind-mounted.
    Bind(PathBuf),
    /// A unix socket: forwarded.
    Forward(PathBuf),
}

/// Validate that a mount source is authorized before binding it into the
/// container, or forwarding it.
///
/// Security rules (enforced in order):
///
/// 1. The path must not go through a symlink inside `home`
///    ([`canonicalize_in_home`]).
/// 2. The canonical path must pass every entry in `forbidden` - any match
///    (exact or subtree, depending on the variant) causes rejection.
/// 3. The canonical path must be under `home`, or for a socket, under `home` or
///    `runtime_dir` (canonical).
/// 4. It must be an exact match for an entry of the allowlist of its type:
///    `allowed_dirs`, `allowed_files` or `allowed_sockets` (which the caller
///    must canonicalize with [`canonicalize_in_home`]). Subtree matching is
///    intentionally rejected - only explicitly listed paths can be mounted.
///    Other special files are rejected.
///
/// Empty allowlists are fine: nothing can be mounted, and an instance that
/// mounts nothing does not call this.
pub fn validate_mount_source(
    path: &Path,
    home: &Path,
    runtime_dir: &Path,
    forbidden: &[Forbidden],
    allowed_dirs: &[PathBuf],
    allowed_files: &[PathBuf],
    allowed_sockets: &[PathBuf],
) -> Result<ValidatedSource> {
    let canonical = canonicalize_in_home(path, home)?;

    for entry in forbidden {
        entry
            .check(&canonical)
            .with_context(|| format!("cannot mount {}", path.display()))?;
    }

    let in_home = is_under_or_eq(&canonical, home);
    let file_type = canonical
        .metadata()
        .with_context(|| format!("cannot read {}", path.display()))?
        .file_type();

    if file_type.is_socket() {
        if !in_home && !is_under_or_eq(&canonical, runtime_dir) {
            bail!(
                "socket {} is not under {} or {}",
                path.display(),
                home.display(),
                runtime_dir.display(),
            );
        }
        if !allowed_sockets.contains(&canonical) {
            bail!(
                "socket {} is not in the allowed_sockets list (exact match required)",
                path.display(),
            );
        }
        return Ok(ValidatedSource::Forward(canonical));
    }

    if !in_home {
        bail!("{} is not under {}", path.display(), home.display());
    }

    if file_type.is_dir() {
        if !allowed_dirs.contains(&canonical) {
            bail!(
                "directory {} is not in the allowed_dirs list (exact match required, subtrees are \
                 not allowed)",
                path.display(),
            );
        }
    } else if file_type.is_file() {
        if !allowed_files.contains(&canonical) {
            bail!(
                "file {} is not in the allowed_files list (exact match required)",
                path.display(),
            );
        }
    } else {
        bail!(
            "{} is neither a directory, a regular file nor a socket",
            path.display(),
        );
    }

    Ok(ValidatedSource::Bind(canonical))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    /// The real list, on a home that has every forbidden path, all of
    /// them allowlisted: only the forbidden list can refuse.
    #[test]
    fn forbidden_mounts_win_over_the_allowlist() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let dirs = [
            "",
            ".config",
            ".config/celily",
            ".config/nvim",
            ".ssh",
            ".gnupg",
            ".local",
            ".local/bin",
            ".local/share",
            ".local/share/applications",
            ".local/share/keyrings",
            "Projects",
        ];
        let files = [
            ".config/celily/profiles.toml",
            ".ssh/id_ed25519",
            ".gnupg/pubring.kbx",
            ".local/share/keyrings/login.keyring",
        ];
        for dir in dirs {
            fs::create_dir_all(home.join(dir)).unwrap();
        }
        for file in files {
            fs::write(home.join(file), "").unwrap();
        }
        // Canonical: home.join("") ends with a slash.
        let allowed_dirs: Vec<_> = dirs
            .iter()
            .map(|dir| home.join(dir).canonicalize().unwrap())
            .collect();
        let allowed_files: Vec<_> = files.iter().map(|file| home.join(file)).collect();
        let forbidden =
            forbidden_paths(&home, &home.join(".config"), &home.join("no-runtime-dir")).unwrap();

        let cases = [
            ("", Some("$HOME is forbidden")),
            (".config", Some("~/.config is forbidden")),
            (".config/nvim", None),
            (".config/celily", Some("under ~/.config/celily")),
            (
                ".config/celily/profiles.toml",
                Some("under ~/.config/celily"),
            ),
            (".ssh", Some("under ~/.ssh")),
            (".ssh/id_ed25519", Some("under ~/.ssh")),
            (".gnupg", Some("under ~/.gnupg")),
            (".gnupg/pubring.kbx", Some("under ~/.gnupg")),
            (".local", Some("~/.local is forbidden")),
            (".local/bin", None),
            (".local/share", Some("~/.local/share is forbidden")),
            (".local/share/applications", None),
            (
                ".local/share/keyrings",
                Some("under ~/.local/share/keyrings"),
            ),
            (
                ".local/share/keyrings/login.keyring",
                Some("under ~/.local/share/keyrings"),
            ),
            ("Projects", None),
        ];
        for (path, refused) in cases {
            let result = validate_mount_source(
                &home.join(path),
                &home,
                &home.join("no-runtime-dir"),
                &forbidden,
                &allowed_dirs,
                &allowed_files,
                &[],
            );
            match (refused, result) {
                (None, Ok(_)) => {},
                (Some(reason), Err(err)) => {
                    assert!(format!("{err:#}").contains(reason), "{path:?}: {err:#}");
                },
                (refused, result) => panic!("{path:?}: expected {refused:?}, got {result:?}"),
            }
        }
    }

    #[test]
    fn validate_rejects_mounts_containing_a_forbidden_subtree() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let dotfiles = home.join("dotfiles");
        fs::create_dir_all(dotfiles.join("ssh")).unwrap();
        fs::create_dir_all(home.join(".config")).unwrap();
        std::os::unix::fs::symlink(dotfiles.join("ssh"), home.join(".ssh")).unwrap();
        let forbidden =
            forbidden_paths(&home, &home.join(".config"), &home.join("no-runtime-dir")).unwrap();

        let err = validate_mount_source(
            &dotfiles,
            &home,
            &home.join("no-runtime-dir"),
            &forbidden,
            std::slice::from_ref(&dotfiles),
            &[],
            &[],
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("path contains ~/.ssh"));
    }

    /// Each type goes by its own allowlist and roots: a socket may live under
    /// `$XDG_RUNTIME_DIR`, a directory or a file may not.
    #[test]
    fn the_type_on_disk_picks_the_allowlist() {
        let tmp = tempfile::tempdir().unwrap();
        let tmp = tmp.path().canonicalize().unwrap();
        let (home, run, elsewhere) = (tmp.join("home"), tmp.join("run"), tmp.join("elsewhere"));
        for dir in [&home, &run, &elsewhere, &home.join("dir"), &run.join("dir")] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(home.join("file"), "").unwrap();
        let sockets = [
            "home/s.sock",
            "run/s.sock",
            "elsewhere/s.sock",
            "run/other.sock",
        ];
        let _listeners: Vec<_> = sockets
            .iter()
            .map(|socket| std::os::unix::net::UnixListener::bind(tmp.join(socket)).unwrap())
            .collect();
        // Every path is in every list: only the type decides which one counts.
        let listed: Vec<_> = [
            "home/dir",
            "home/file",
            "home/s.sock",
            "run/s.sock",
            "run/dir",
            "elsewhere/s.sock",
        ]
        .iter()
        .map(|path| tmp.join(path))
        .collect();
        let validate = |path: &str, dirs: &[PathBuf], files: &[PathBuf], sockets: &[PathBuf]| {
            validate_mount_source(&tmp.join(path), &home, &run, &[], dirs, files, sockets)
                .map_err(|err| format!("{err:#}"))
        };
        let all = |path: &str| validate(path, &listed, &listed, &listed);

        assert_eq!(
            all("home/dir"),
            Ok(ValidatedSource::Bind(tmp.join("home/dir")))
        );
        assert_eq!(
            all("home/file"),
            Ok(ValidatedSource::Bind(tmp.join("home/file")))
        );
        assert_eq!(
            all("home/s.sock"),
            Ok(ValidatedSource::Forward(tmp.join("home/s.sock")))
        );
        assert_eq!(
            all("run/s.sock"),
            Ok(ValidatedSource::Forward(tmp.join("run/s.sock")))
        );
        assert!(all("run/dir").unwrap_err().contains("is not under"));
        assert!(
            all("elsewhere/s.sock")
                .unwrap_err()
                .contains("is not under")
        );
        assert!(
            all("run/other.sock")
                .unwrap_err()
                .contains("not in the allowed_sockets")
        );
        let socket = validate("home/s.sock", &listed, &listed, &[]).unwrap_err();
        assert!(socket.contains("not in the allowed_sockets"), "{socket}");
        let dir = validate("home/dir", &[], &listed, &listed).unwrap_err();
        assert!(dir.contains("not in the allowed_dirs"), "{dir}");
        let file = validate("home/file", &listed, &[], &listed).unwrap_err();
        assert!(file.contains("not in the allowed_files"), "{file}");
    }

    /// The real list, on sockets: each entry refuses its socket.
    #[test]
    fn forbidden_sockets_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let tmp = tmp.path().canonicalize().unwrap();
        let under = |label| format!("path is under {label} (forbidden)");
        let cases = [
            ("home/.ssh/agent/s.1", Some(under("~/.ssh"))),
            ("home/.ssh/cm-0123abcd", Some(under("~/.ssh"))),
            ("home/.gnupg/S.gpg-agent", Some(under("~/.gnupg"))),
            ("home/.gnupg/S.gpg-agent.ssh", Some(under("~/.gnupg"))),
            ("home/.config/x.sock", None),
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
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        let home = tmp.join("home");
        let forbidden = forbidden_paths(&home, &home.join(".config"), &tmp.join("run")).unwrap();

        for (path, refused) in cases {
            let err = forbidden
                .iter()
                .find_map(|entry| entry.check(&tmp.join(path)).err());
            assert_eq!(err.map(|err| err.to_string()), refused, "{path}");
        }
    }
}
