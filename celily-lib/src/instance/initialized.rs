use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use tokio::process::Command;
use tracing::{debug, info};

use super::{Instance, InstanceError, InstanceGuard, Running};
use crate::backend::{Device, InstanceBackend};
use crate::mount::AccessMode;
use crate::network::{HTTP_SOCKET, NetworkError, NetworkIsolation, Relay, RelayError};

/// celily's sockets in the instance: mount point and device name.
const SOCKETS_DIR: &str = "/run/celily/sockets";
const SOCKETS_DEVICE: &str = "celily-sockets";

/// Where `celily-relay` is pushed in the instance: gone with a reboot, like
/// the relay process.
const RELAY_PATH: &str = "/run/celily/celily-relay";

/// Where the HTTP relay listens: the proxy of the instance's clients
/// (`HTTP_PROXY`).
pub(super) const HTTP_RELAY_ADDRESS: &str = "127.0.0.1:34975";

// ---------------------------------------------------------------------------
// Initialized state
// ---------------------------------------------------------------------------

/// Instance created, devices attached, network isolation active.
/// Ready to be started.
pub struct Initialized<IB: InstanceBackend> {
    /// RAII guard -- deletes the instance on drop (unless keep).
    /// Declared before `isolation` so the instance is deleted before
    /// the proxy stops.
    pub guard: InstanceGuard<IB>,
    /// Network isolation (the proxy).
    pub isolation: NetworkIsolation,
    /// PEM-encoded CA certificate of the MITM proxy.
    pub ca_cert: String,
}

// ---------------------------------------------------------------------------
// Initialized -> Running
// ---------------------------------------------------------------------------

impl<IB: InstanceBackend> Instance<IB, Initialized<IB>> {
    pub fn name(&self) -> &str {
        &self.config.name
    }

    #[expect(
        clippy::too_many_lines,
        reason = "includes the systemd wait, which belongs in distro code"
    )]
    pub async fn start(self) -> Result<Instance<IB, Running<IB>>, InstanceError<IB::Error>> {
        self.backend
            .start(&self.config.name)
            .await
            .map_err(|e| InstanceError::backend("failed to start instance", e))?;

        let mut ready = false;
        for attempt in 0..60 {
            match self
                .backend
                .exec_stdout(&self.config.name, &["systemctl", "is-system-running"])
                .await
            {
                Ok(out) if out.trim() == "running" => {
                    ready = true;
                    break;
                },
                Ok(out) => debug!(
                    instance = %self.config.name,
                    attempt,
                    state = out.trim(),
                    "system not running yet",
                ),
                Err(e) => debug!(
                    instance = %self.config.name,
                    attempt,
                    error = %e,
                    "systemctl is-system-running failed",
                ),
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        if !ready {
            return Err(InstanceError::Timeout {
                name: self.config.name.clone(),
            });
        }

        let container_cert_path = format!(
            "{}/mitm-ca-cert.pem",
            self.config.distro.ca_cert_anchors_dir(),
        );
        self.backend
            .write_file(
                &self.config.name,
                self.state.ca_cert.as_bytes(),
                &container_cert_path,
                "0644",
                0,
                0,
            )
            .await
            .map_err(|e| InstanceError::backend("failed to push CA cert", e))?;

        self.backend
            .exec_stdout(
                &self.config.name,
                &[self.config.distro.rebuild_trust_store_command()],
            )
            .await
            .map_err(|e| InstanceError::backend("failed to rebuild trust store", e))?;

        info!(instance = %self.config.name, "CA cert pushed, trust store rebuilt");

        self.mount_sockets().await?;
        self.push_relay().await?;
        let http_relay = self.start_relay().await?;

        {
            let mut parents = BTreeSet::new();
            for mount in &self.config.mounts {
                let mut current = mount.target.parent();
                while let Some(parent) = current {
                    if parent == self.config.container_home
                        || !parent.starts_with(&self.config.container_home)
                    {
                        break;
                    }
                    if self.config.mounts.iter().any(|m| m.target == parent) {
                        break;
                    }
                    parents.insert(parent.to_path_buf());
                    current = parent.parent();
                }
            }
            for parent in &parents {
                let owner = format!(
                    "{}:{}",
                    self.config.container_uid, self.config.container_gid
                );
                self.backend
                    .exec_stdout(
                        &self.config.name,
                        &["chown", &owner, &parent.display().to_string()],
                    )
                    .await
                    .map_err(|e| InstanceError::backend("failed to chown mount parent", e))?;
            }
        }

        Ok(Instance {
            backend: self.backend,
            secret_provider: self.secret_provider,
            config: self.config,
            state: Running {
                http_relay,
                guard: self.state.guard,
                isolation: self.state.isolation,
            },
        })
    }

    /// Mount celily's sockets directory, read-only, once systemd runs: its
    /// tmpfs on /run would hide an earlier mount.
    async fn mount_sockets(&self) -> Result<(), InstanceError<IB::Error>> {
        // Ceiling: under raw.idmap (read-write bind mounts only), guest root
        // can probably remount this read-write (untested), then break its
        // own sockets or fill the host's runtime directory. The CA stays out
        // of reach. Upgrade path: one file device per socket.
        let sockets = Device::Disk {
            source: self.state.isolation.proxy.sockets_dir.clone(),
            target: SOCKETS_DIR.into(),
            access: AccessMode::ReadOnly,
        };
        self.backend
            .add_device(&self.config.name, SOCKETS_DEVICE, &sockets)
            .await
            .map_err(|e| InstanceError::backend("failed to mount celily's sockets", e))
    }

    /// Push `celily-relay` into the instance.
    async fn push_relay(&self) -> Result<(), InstanceError<IB::Error>> {
        // Megabytes the session has no use for: dropped on return.
        let mut relay = Vec::new();
        (&self.config.relay)
            .read_to_end(&mut relay)
            .map_err(|source| {
                NetworkError::from(RelayError::Io {
                    context: "failed to read celily-relay".into(),
                    source,
                })
            })?;
        self.backend
            .write_file(&self.config.name, &relay, RELAY_PATH, "0755", 0, 0)
            .await
            .map_err(|e| InstanceError::backend("failed to push celily-relay", e))
    }

    /// Run the HTTP relay as root, until it listens.
    async fn start_relay(&self) -> Result<Relay, InstanceError<IB::Error>> {
        // Ceiling: the HTTP relay needs no privilege, but nobody (65534) is
        // shared with the image's daemons. Upgrade path: a uid of its own.
        let argv = self.backend.exec_argv(
            &self.config.name,
            &[
                RELAY_PATH.into(),
                HTTP_RELAY_ADDRESS.into(),
                format!("unix:{SOCKETS_DIR}/{HTTP_SOCKET}"),
            ],
            &[],
            Path::new("/"),
            0,
            0,
        );
        let mut command = Command::new(&argv[0]);
        command.args(&argv[1..]);
        Ok(Relay::start(command).await.map_err(NetworkError::from)?)
    }
}
