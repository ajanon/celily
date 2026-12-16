use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::{Forbidden, canonicalize_in_home};
use crate::util::is_under_or_eq;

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
    use super::*;

    #[test]
    fn validate_rejects_forbidden_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let config = home.join(".config");
        let celily_dir = config.join("celily");
        let nvim_dir = config.join("nvim");
        let projects_dir = home.join("Projects");
        let ssh_dir = home.join(".ssh");
        let gnupg_dir = home.join(".gnupg");
        let local_dir = home.join(".local");
        let local_share_dir = local_dir.join("share");
        let keyrings_dir = local_share_dir.join("keyrings");
        let local_bin_dir = local_dir.join("bin");
        let local_share_apps_dir = local_share_dir.join("applications");

        std::fs::create_dir_all(home.join("Projects")).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir_all(&celily_dir).unwrap();
        std::fs::write(celily_dir.join("profiles.toml"), "").unwrap();
        std::fs::create_dir_all(&nvim_dir).unwrap();
        std::fs::create_dir_all(&projects_dir).unwrap();
        std::fs::create_dir_all(&ssh_dir).unwrap();
        std::fs::write(ssh_dir.join("id_rsa"), "fake-key").unwrap();
        std::fs::create_dir_all(&gnupg_dir).unwrap();
        std::fs::write(gnupg_dir.join("secring.gpg"), "fake-gpg").unwrap();
        std::fs::create_dir_all(&keyrings_dir).unwrap();
        std::fs::write(keyrings_dir.join("login.keyring"), "fake-keyring").unwrap();
        std::fs::create_dir_all(&local_bin_dir).unwrap();
        std::fs::create_dir_all(&local_share_apps_dir).unwrap();

        let canon_home = canonic_path(&home);
        let canon_config = canonic_path(&config);

        let forbidden = vec![
            Forbidden::exact(canon_home.clone(), "$HOME"),
            Forbidden::exact(canon_config.clone(), "~/.config"),
            Forbidden::exact(canonic_path(&local_dir), "~/.local"),
            Forbidden::exact(canonic_path(&local_share_dir), "~/.local/share"),
            Forbidden::under(&canon_config, "celily", "~/.config/celily").unwrap(),
            Forbidden::under(&canon_home, ".ssh", "~/.ssh").unwrap(),
            Forbidden::under(&canon_home, ".gnupg", "~/.gnupg").unwrap(),
            Forbidden::under(
                &canon_home,
                ".local/share/keyrings",
                "~/.local/share/keyrings",
            )
            .unwrap(),
        ];

        // The allowlist includes blocked paths to verify that the forbidden
        // list takes priority - these are all hard-blocked regardless.
        let canon_allowed = vec![
            canonic_path(&projects_dir),
            canonic_path(&nvim_dir),
            canonic_path(&local_bin_dir),
            canonic_path(&local_share_apps_dir),
            canonic_path(&config),
            canonic_path(&celily_dir),
            canonic_path(&ssh_dir),
            canonic_path(&gnupg_dir),
            canonic_path(&local_dir),
            canonic_path(&local_share_dir),
            canonic_path(&keyrings_dir),
        ];
        let empty_files: Vec<PathBuf> = vec![];

        // Reject $HOME directly
        let err =
            validate_mount_source(&home, &canon_home, &forbidden, &canon_allowed, &empty_files)
                .unwrap_err();
        assert!(format!("{err:#}").contains("$HOME is forbidden"));

        // Reject ~/.config directly
        let err = validate_mount_source(
            &config,
            &canon_home,
            &forbidden,
            &canon_allowed,
            &empty_files,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("~/.config is forbidden"));

        // Reject ~/.config/celily
        let err = validate_mount_source(
            &celily_dir,
            &canon_home,
            &forbidden,
            &canon_allowed,
            &empty_files,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("~/.config/celily"));

        // Reject anything under ~/.config/celily
        let err = validate_mount_source(
            &celily_dir.join("profiles.toml"),
            &canon_home,
            &forbidden,
            &canon_allowed,
            &empty_files,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("~/.config/celily"));

        // Reject ~/.ssh directly
        let err = validate_mount_source(
            &ssh_dir,
            &canon_home,
            &forbidden,
            &canon_allowed,
            &empty_files,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("~/.ssh"));

        // Reject file under ~/.ssh
        let err = validate_mount_source(
            &ssh_dir.join("id_rsa"),
            &canon_home,
            &forbidden,
            &canon_allowed,
            &empty_files,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("~/.ssh"));

        // Reject ~/.gnupg directly
        let err = validate_mount_source(
            &gnupg_dir,
            &canon_home,
            &forbidden,
            &canon_allowed,
            &empty_files,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("~/.gnupg"));

        // Reject file under ~/.gnupg
        let err = validate_mount_source(
            &gnupg_dir.join("secring.gpg"),
            &canon_home,
            &forbidden,
            &canon_allowed,
            &empty_files,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("~/.gnupg"));

        // Reject ~/.local directly
        let err = validate_mount_source(
            &local_dir,
            &canon_home,
            &forbidden,
            &canon_allowed,
            &empty_files,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("~/.local is forbidden"));

        // Reject ~/.local/share directly
        let err = validate_mount_source(
            &local_share_dir,
            &canon_home,
            &forbidden,
            &canon_allowed,
            &empty_files,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("~/.local/share is forbidden"));

        // Reject ~/.local/share/keyrings
        let err = validate_mount_source(
            &keyrings_dir,
            &canon_home,
            &forbidden,
            &canon_allowed,
            &empty_files,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("~/.local/share/keyrings"));

        // Reject file under ~/.local/share/keyrings
        let err = validate_mount_source(
            &keyrings_dir.join("login.keyring"),
            &canon_home,
            &forbidden,
            &canon_allowed,
            &empty_files,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("~/.local/share/keyrings"));

        // ~/.local/bin is NOT blocked - only ~/.local itself is Exact-blocked
        assert!(
            validate_mount_source(
                &local_bin_dir,
                &canon_home,
                &forbidden,
                &canon_allowed,
                &empty_files
            )
            .is_ok()
        );

        // ~/.local/share/applications is NOT blocked - ~/.local/share is
        // Exact-blocked but children (other than keyrings/) are fine
        assert!(
            validate_mount_source(
                &local_share_apps_dir,
                &canon_home,
                &forbidden,
                &canon_allowed,
                &empty_files
            )
            .is_ok()
        );

        // ~/.config/nvim is allowed (if in allowlist)
        assert!(
            validate_mount_source(
                &nvim_dir,
                &canon_home,
                &forbidden,
                &canon_allowed,
                &empty_files
            )
            .is_ok()
        );

        // Regular directory under home is allowed
        assert!(
            validate_mount_source(
                &projects_dir,
                &canon_home,
                &forbidden,
                &canon_allowed,
                &empty_files
            )
            .is_ok()
        );
    }

    fn canonic_path(path: &Path) -> PathBuf {
        path.canonicalize().unwrap()
    }

    #[test]
    fn validate_rejects_mounts_containing_a_forbidden_subtree() {
        let tmp = tempfile::tempdir().unwrap();
        let home = canonic_path(tmp.path());
        let dotfiles = home.join("dotfiles");
        std::fs::create_dir_all(dotfiles.join("ssh")).unwrap();
        std::os::unix::fs::symlink(dotfiles.join("ssh"), home.join(".ssh")).unwrap();
        let forbidden = vec![Forbidden::under(&home, ".ssh", "~/.ssh").unwrap()];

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
