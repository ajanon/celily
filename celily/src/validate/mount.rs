use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::{Forbidden, canonicalize_in_home};
use crate::util::is_under_or_eq;

/// Paths no mount may expose, whatever the allowlists say. `home` is
/// canonical. Missing paths are skipped: no `~/.ssh`, nothing to protect.
pub fn forbidden_mounts(home: &Path, config_dir: &Path) -> Result<Vec<Forbidden>> {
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
    forbidden.extend(Forbidden::under(home, ".ssh", "~/.ssh"));
    forbidden.extend(Forbidden::under(home, ".gnupg", "~/.gnupg"));
    forbidden.extend(Forbidden::under(
        home,
        ".local/share/keyrings",
        "~/.local/share/keyrings",
    ));
    Ok(forbidden)
}

/// Validate that a mount source is authorized before binding it into the
/// container.
///
/// Security rules (enforced in order):
///
/// 1. At least one of `allowed_dirs` or `allowed_files` must be non-empty (set
///    in the config at `allowed_dirs` / `allowed_files`).
/// 2. The path must not go through a symlink inside `home`
///    ([`canonicalize_in_home`]).
/// 3. The canonical path must pass every entry in `forbidden` - any match
///    (exact or subtree, depending on the variant) causes rejection.
/// 4. The canonical path must be under `home` - mounting outside `$HOME` is
///    rejected.
/// 5. If the path is a directory, it must be an exact match for an entry in
///    `allowed_dirs` (which the caller must canonicalize with
///    [`canonicalize_in_home`]). If it is a file, it must be an exact match for
///    an entry in `allowed_files` (same). Subtree matching is intentionally
///    rejected - only explicitly listed paths can be mounted. Sockets and other
///    special files are rejected.
pub fn validate_mount_source(
    path: &Path,
    home: &Path,
    forbidden: &[Forbidden],
    allowed_dirs: &[PathBuf],
    allowed_files: &[PathBuf],
) -> Result<PathBuf> {
    if allowed_dirs.is_empty() && allowed_files.is_empty() {
        bail!(
            "allowed_dirs and allowed_files are empty: configure at least one in a fragment of \
             the profile (~/.config/celily/fragments)"
        );
    }

    let canonical = canonicalize_in_home(path, home)?;

    for entry in forbidden {
        entry
            .check(&canonical)
            .with_context(|| format!("cannot mount {}", path.display()))?;
    }

    if !is_under_or_eq(&canonical, home) {
        bail!("{} is not under {}", path.display(), home.display());
    }

    let is_dir = canonical.is_dir();
    let is_file = canonical.is_file();

    if is_dir {
        if !allowed_dirs.iter().any(|d| d == &canonical) {
            bail!(
                "directory {} is not in the allowed_dirs list (exact match required, subtrees are \
                 not allowed)",
                path.display(),
            );
        }
    } else if is_file {
        if !allowed_files.iter().any(|f| f == &canonical) {
            bail!(
                "file {} is not in the allowed_files list (exact match required)",
                path.display(),
            );
        }
    } else {
        bail!(
            "{} is neither a regular file nor a directory",
            path.display(),
        );
    }

    Ok(canonical)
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
        let forbidden = forbidden_mounts(&home, &home.join(".config")).unwrap();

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
                &forbidden,
                &allowed_dirs,
                &allowed_files,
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
        let forbidden = forbidden_mounts(&home, &home.join(".config")).unwrap();

        let err = validate_mount_source(
            &dotfiles,
            &home,
            &forbidden,
            std::slice::from_ref(&dotfiles),
            &[],
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("path contains ~/.ssh"));
    }
}
