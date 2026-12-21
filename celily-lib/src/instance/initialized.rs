use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use tokio::process::Command;
use tracing::{debug, info};

use super::info::{NetworkInfo, RuleInfo, SandboxInfo};
use super::{Instance, InstanceError, InstanceGuard, Running};
use crate::backend::{Device, InstanceBackend};
use crate::network::{HTTP_SOCKET, NetworkError, NetworkIsolation, Relay, RelayError, socket_name};

/// celily's directory in the instance: everything it places there, and
/// nothing else, so no mount or volume target may overlap it.
pub(super) const CELILY_DIR: &str = "/run/celily";

/// celily's sockets in the instance: mount point and device name.
pub(super) const SOCKETS_DIR: &str = "/run/celily/sockets";
const SOCKETS_DEVICE: &str = "celily-sockets";

/// Where `celily-relay` is pushed in the instance: gone with a reboot, like
/// the relay process.
pub(super) const RELAY_PATH: &str = "/run/celily/celily-relay";

/// Where the instance's description of itself is written, when asked for.
pub(super) const INFO_PATH: &str = "/run/celily/info.json";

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
    /// Network isolation: the HTTP proxy and the socket mounts.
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
        self.link_sockets().await?;
        if self.config.sandbox_info {
            self.write_info().await?;
        }

        {
            let mut parents = BTreeSet::new();
            let targets = self.config.mounts.iter().map(|mount| &mount.target);
            let sockets = self.config.sockets.iter().map(|socket| &socket.target);
            for target in targets.chain(sockets) {
                let mut current = target.parent();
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
        let sockets = Device::Disk {
            source: self.state.isolation.proxy.sockets_dir.clone(),
            target: SOCKETS_DIR.into(),
        };
        self.backend
            .add_device(&self.config.name, SOCKETS_DEVICE, &sockets)
            .await
            .map_err(|e| InstanceError::backend("failed to mount celily's sockets", e))
    }

    /// Make each socket mount's target a symlink to its socket in the
    /// sockets directory. After the sockets mount: a target on /run would be
    /// hidden by systemd's tmpfs otherwise. Parents come from `mkdir -p`,
    /// root's and 0755: LXD's `--create-dirs` makes them 0750, which the
    /// instance's user could not go through outside its home.
    async fn link_sockets(&self) -> Result<(), InstanceError<IB::Error>> {
        if self.config.sockets.is_empty() {
            return Ok(());
        }
        let parents: Vec<String> = self
            .config
            .sockets
            .iter()
            .filter_map(|socket| socket.target.parent())
            .map(|parent| parent.display().to_string())
            .collect();
        let mut mkdir = vec!["mkdir", "-p"];
        mkdir.extend(parents.iter().map(String::as_str));
        self.backend
            .exec_stdout(&self.config.name, &mkdir)
            .await
            .map_err(|e| InstanceError::backend("failed to create socket mount parents", e))?;
        for (index, socket) in self.config.sockets.iter().enumerate() {
            let link = format!("{SOCKETS_DIR}/{}", socket_name(index));
            self.backend
                .create_symlink(
                    &self.config.name,
                    &socket.target.display().to_string(),
                    &link,
                )
                .await
                .map_err(|e| InstanceError::backend("failed to link a socket mount", e))?;
        }
        Ok(())
    }

    /// Write [`INFO_PATH`], readable by every user of the instance.
    async fn write_info(&self) -> Result<(), InstanceError<IB::Error>> {
        let info = SandboxInfo {
            network: NetworkInfo {
                proxy: format!("http://{HTTP_RELAY_ADDRESS}"),
                allow: self
                    .config
                    .network
                    .allow
                    .iter()
                    .map(RuleInfo::new)
                    .collect(),
            },
        };
        let mut json =
            serde_json::to_vec_pretty(&info).expect("strings, numbers and lists always serialize");
        json.push(b'\n');
        self.backend
            .write_file(&self.config.name, &json, INFO_PATH, "0644", 0, 0)
            .await
            .map_err(|e| InstanceError::backend("failed to write sandbox info", e))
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
