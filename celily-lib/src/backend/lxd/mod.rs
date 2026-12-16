pub mod instance;
mod payload;

use crate::command::{AsyncCommandExt, CommandError};

/// LXC-family backend -- spawns the `lxc` or `incus` CLI for all operations.
///
/// The [`lxd`](Self::lxd) and [`incus`](Self::incus) constructors select the
/// daemon. `remote` and `project` scope all invocations, `pool` holds the
/// root disk.
#[derive(Debug, Clone)]
pub struct LxcBackend {
    pub remote: Option<String>,
    pub project: Option<String>,
    pub pool: String,
    daemon: Daemon,
}

/// The daemon behind the CLI: everything that differs between LXD and Incus.
#[derive(Debug, Clone, Copy)]
enum Daemon {
    Lxd,
    Incus,
}

impl Daemon {
    fn binary(self) -> &'static str {
        match self {
            Self::Lxd => "lxc",
            Self::Incus => "incus",
        }
    }

    /// The instance key that hides the guest API (`/dev/lxd`,
    /// `/dev/incus`). Incus renamed LXD's key and rejects the old name.
    fn guest_api_key(self) -> &'static str {
        match self {
            Self::Lxd => "security.devlxd",
            Self::Incus => "security.guestapi",
        }
    }

    /// The instance config entry that turns UEFI secure boot off on VMs.
    fn no_secure_boot(self) -> (&'static str, &'static str) {
        match self {
            Self::Lxd => ("boot.mode", "uefi-nosecureboot"),
            Self::Incus => ("security.secureboot", "false"),
        }
    }
}

impl LxcBackend {
    /// Backend targeting the LXD daemon.
    pub fn lxd() -> Self {
        Self {
            remote: None,
            project: None,
            pool: "default".into(),
            daemon: Daemon::Lxd,
        }
    }

    /// Backend targeting the Incus daemon.
    pub fn incus() -> Self {
        Self {
            remote: None,
            project: None,
            pool: "default".into(),
            daemon: Daemon::Incus,
        }
    }

    /// Convenience alias for [`lxd`](Self::lxd).
    pub fn new() -> Self {
        Self::lxd()
    }

    /// Ensure the configured LXD project exists, using one that does.
    ///
    /// Does nothing when [`project`](Self::project) is `None`. `project
    /// show` first: a restricted certificate (incus-user provisions
    /// those) can use an existing project but never create one. A
    /// missing project is created with `features.images=true`. Profiles
    /// are never used: instances are created without any.
    pub async fn ensure_project(&self) -> Result<(), CommandError> {
        let Some(ref project) = self.project else {
            return Ok(());
        };

        if self
            .lxc_project_command_async()
            .args(["project", "show", project])
            .run()
            .await
            .is_ok()
        {
            return Ok(());
        }

        let create = self
            .lxc_project_command_async()
            .args([
                "project",
                "create",
                project,
                "--config",
                "features.images=true",
            ])
            .run()
            .await;

        // A restricted certificate cannot create projects, and could not
        // show this one either: a trust-setup problem, not a missing
        // project. Hint at the fix alongside the raw 403.
        if let Err(CommandError::NonZero {
            stderr: Some(stderr),
            ..
        }) = &create
            && stderr.contains("Certificate is restricted")
        {
            tracing::error!(
                "the client certificate is restricted and cannot create project {project}: \
                 pre-create it and grant the certificate access to it, or use an unrestricted \
                 certificate"
            );
        }

        create
    }

    /// Build a command scoped to the configured project.
    pub(super) fn lxc_project_command(&self) -> std::process::Command {
        let mut cmd = std::process::Command::new(self.daemon.binary());
        if let Some(ref project) = self.project {
            cmd.args(["--project", project]);
        }
        if let Some(ref remote) = self.remote {
            cmd.args(["--remote", remote]);
        }
        cmd
    }

    /// Async variant of [`lxc_project_command`](Self::lxc_project_command).
    pub(super) fn lxc_project_command_async(&self) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(self.daemon.binary());
        if let Some(ref project) = self.project {
            cmd.args(["--project", project]);
        }
        if let Some(ref remote) = self.remote {
            cmd.args(["--remote", remote]);
        }
        cmd
    }
}
