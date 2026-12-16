mod mount;
mod proxy;
mod worktree;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

pub use self::mount::{forbidden_mounts, validate_mount_source};
pub use self::proxy::validate_proxy_connect;
pub use self::worktree::validate_worktree_preconditions;
use crate::util::is_under_or_eq;

/// Error returned when a path matches a [`Forbidden`] entry.
#[derive(Debug, thiserror::Error)]
pub enum ForbiddenError {
    #[error("{label} is forbidden")]
    Exact { label: &'static str },
    #[error("path is under {label} (forbidden)")]
    Subtree { label: &'static str },
    #[error("path contains {label} (forbidden)")]
    Contains { label: &'static str },
}
/// A path that may not be bind-mounted into the container.
///
/// `Exact` forbids only the path itself - children remain mountable.
/// `Subtree` forbids the path, everything underneath it, and every path
/// containing it: a symlinked layout (`~/.ssh -> ~/dotfiles/ssh`) can put
/// it under a directory that is not forbidden itself.
///
/// Constructors `exact()` / `under()` handle canonicalization and can return
/// `None` if the path does not exist (graceful skip).
pub enum Forbidden {
    Exact {
        canonical: PathBuf,
        label: &'static str,
    },
    Subtree {
        canonical: PathBuf,
        label: &'static str,
    },
}

impl Forbidden {
    /// Forbid only the exact canonical path.
    /// The caller must pass an already-canonicalized path.
    pub fn exact(canonical: PathBuf, label: &'static str) -> Self {
        Self::Exact { canonical, label }
    }

    /// Forbid the directory joined from `base`/`segment` and all paths
    /// underneath. Returns `None` if the resulting path cannot be
    /// canonicalized (e.g. the directory does not exist).
    pub fn under(base: &Path, segment: &str, label: &'static str) -> Option<Self> {
        let canonical = base.join(segment).canonicalize().ok()?;
        Some(Self::Subtree { canonical, label })
    }

    /// Check whether a canonical path violates this forbidden entry.
    ///
    /// Returns `Ok(())` if allowed, or a [`ForbiddenError`] describing
    /// the violation.
    pub fn check(&self, canonical: &Path) -> Result<(), ForbiddenError> {
        match self {
            Forbidden::Exact {
                canonical: blocked,
                label,
            } if canonical == blocked => Err(ForbiddenError::Exact { label: *label }),
            Forbidden::Subtree {
                canonical: blocked,
                label,
            } if is_under_or_eq(canonical, blocked) => {
                Err(ForbiddenError::Subtree { label: *label })
            },
            Forbidden::Subtree {
                canonical: blocked,
                label,
            } if is_under_or_eq(blocked, canonical) => {
                Err(ForbiddenError::Contains { label: *label })
            },
            _ => Ok(()),
        }
    }
}

/// Canonicalize `path`, refusing it if it goes through a symlink inside
/// `home` (canonical). A sandbox with write access to a directory there could
/// swap one of its entries for a symlink, and the next run would follow it
/// out of the mount, or into an allowlist entry. Symlinks outside `home`
/// (`/home -> /var/home`) are not the sandbox's to plant, so they are fine.
///
/// Ceiling: checked at launch. A sandbox still running from another session
/// could swap a component between this check and LXD mounting the path.
pub fn canonicalize_in_home(path: &Path, home: &Path) -> Result<PathBuf> {
    let absolute =
        std::path::absolute(path).with_context(|| format!("cannot resolve {}", path.display()))?;
    for ancestor in absolute.ancestors() {
        let in_home = || {
            ancestor
                .parent()
                .and_then(|parent| parent.canonicalize().ok())
                .is_some_and(|parent| is_under_or_eq(&parent, home))
        };
        if ancestor.is_symlink() && in_home() {
            bail!(
                "{} goes through the symlink {} (symlinks under $HOME are not followed)",
                path.display(),
                ancestor.display(),
            );
        }
    }
    absolute
        .canonicalize()
        .with_context(|| format!("cannot resolve {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonicalize_in_home_refuses_symlinks_under_home_only() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().canonicalize().unwrap();
        let home = tmp.join("home");
        std::fs::create_dir_all(home.join("work/real")).unwrap();
        std::fs::create_dir_all(home.join(".config/gh")).unwrap();
        // A sandbox with work/ read-write swaps an allowlisted entry.
        std::os::unix::fs::symlink(home.join(".config/gh"), home.join("work/swapped")).unwrap();
        // A symlinked $HOME is not the sandbox's doing.
        std::os::unix::fs::symlink(&home, tmp.join("home-link")).unwrap();

        let err = canonicalize_in_home(&home.join("work/swapped"), &home).unwrap_err();
        assert!(format!("{err:#}").contains("goes through the symlink"));
        let err = canonicalize_in_home(&home.join("work/swapped/hosts.yml"), &home).unwrap_err();
        assert!(format!("{err:#}").contains("goes through the symlink"));
        assert_eq!(
            canonicalize_in_home(&tmp.join("home-link/work/real"), &home).unwrap(),
            home.join("work/real"),
        );
    }
}
