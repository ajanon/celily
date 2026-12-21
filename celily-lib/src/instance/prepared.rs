use std::fs::File;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use tracing::warn;

use super::initialized::CELILY_DIR;
use super::{
    Initialized,
    Instance,
    InstanceError,
    InstanceGuard,
    InstanceKind,
    LaunchConfig,
    Running,
    TargetError,
};
use crate::backend::{Device, InstanceBackend, InstanceConfig};
use crate::distro::DistroKind;
use crate::limits::Limits;
use crate::mount::{Mount, SocketMount};
use crate::network::NetworkIsolation;
use crate::network::params::NetworkParams;
use crate::secrets::{SecretError, SecretProvider};

// ---------------------------------------------------------------------------
// Prepared state
// ---------------------------------------------------------------------------

/// No runtime state -- configuration has been assembled but the backend
/// instance has not been created yet.
pub struct Prepared;

// ---------------------------------------------------------------------------
// Builder
// ---------------------------------------------------------------------------

#[bon::bon]
impl<IB: InstanceBackend> Instance<IB, Prepared> {
    #[builder(finish_fn = build)]
    #[allow(clippy::needless_pass_by_value, clippy::too_many_arguments)]
    pub fn prepare(
        backend: Arc<IB>,
        image: String,
        name: Option<String>,
        #[builder(default)] kind: InstanceKind,
        distro: DistroKind,
        limits: Limits,
        network: NetworkParams,
        /// The user's runtime directory, absolute: celily's private directory
        /// goes there (the proxy CA, the sockets the instance mounts).
        runtime_dir: PathBuf,
        /// The `celily-relay` binary, for the guest: static, or linked
        /// against a C library the guest has. Read only to push it.
        relay: File,
        #[builder(default)] mounts: Vec<Mount>,
        /// Host sockets: validated by the caller, like mount sources.
        #[builder(default)]
        sockets: Vec<SocketMount>,
        #[builder(default)] extra_devices: Vec<Device>,
        secret_provider: Option<Box<dyn SecretProvider<Error = SecretError>>>,
        #[builder(default = 1000)] container_uid: u32,
        #[builder(default = 1000)] container_gid: u32,
        #[builder(default = 1000)] exec_uid: u32,
        #[builder(default = 1000)] exec_gid: u32,
        #[builder(default = PathBuf::from("/home/dev"))] container_home: PathBuf,
        #[builder(default)] security_nesting: bool,
        #[builder(default = true)] secure_boot: bool,
        #[builder(default)] ephemeral: bool,
        #[builder(default)] keep: bool,
        #[builder(default)] description: String,
        /// Write `/run/celily/info.json` in the instance: the network rules,
        /// without secret names or header values. Off by default: it tells
        /// the instance which hosts it can reach, and where the proxy adds
        /// credentials.
        #[builder(default)]
        sandbox_info: bool,
    ) -> Self {
        let name = name.unwrap_or_else(|| {
            let uuid = uuid::Uuid::new_v4().to_string();
            uuid[..8].to_string()
        });

        let config = LaunchConfig {
            image,
            name,
            kind,
            distro,
            mounts,
            sockets,
            extra_devices,
            container_uid,
            container_gid,
            exec_uid,
            exec_gid,
            container_home,
            security_nesting,
            secure_boot,
            ephemeral,
            keep,
            description,
            sandbox_info,
            limits,
            network,
            runtime_dir,
            relay,
        };

        Self {
            backend,
            secret_provider,
            config,
            state: Prepared,
        }
    }
}

// ---------------------------------------------------------------------------
// Prepared -> Initialized
// ---------------------------------------------------------------------------

impl<IB: InstanceBackend> Instance<IB, Prepared> {
    /// Every mount, socket and volume target, checked before anything is
    /// created.
    fn check_targets(&self) -> Result<(), InstanceError<IB::Error>> {
        let mounts = self.config.mounts.iter().map(|mount| &mount.target);
        let sockets = self.config.sockets.iter().map(|socket| &socket.target);
        let devices = self.config.extra_devices.iter().map(|device| match device {
            Device::Disk { target, .. } | Device::Volume { target, .. } => target,
        });
        for target in mounts.chain(sockets).chain(devices) {
            check_target(target).map_err(|reason| InstanceError::InvalidTarget {
                target: target.clone(),
                reason,
            })?;
        }
        Ok(())
    }

    /// Mounts, then caller-built devices. File mounts are skipped on VMs;
    /// names keep their index, so a skip leaves a gap.
    fn assemble_devices(&self) -> Vec<(String, Device)> {
        let mut devices =
            Vec::with_capacity(self.config.mounts.len() + self.config.extra_devices.len());
        for (i, mount) in self.config.mounts.iter().enumerate() {
            if self.config.kind == InstanceKind::Vm && mount.source.is_file() {
                warn!(
                    instance = %self.config.name,
                    source = %mount.source.display(),
                    "skipping file-based mount on VM (not supported by LXD/Incus)"
                );
                continue;
            }
            devices.push((
                format!("mount{i}"),
                Device::Disk {
                    source: mount.source.clone(),
                    target: mount.target.clone(),
                },
            ));
        }
        for (i, device) in self.config.extra_devices.iter().enumerate() {
            devices.push((format!("extra{i}"), device.clone()));
        }
        devices
    }

    pub async fn init(self) -> Result<Instance<IB, Initialized<IB>>, InstanceError<IB::Error>> {
        if self.config.kind == InstanceKind::Vm {
            return Err(InstanceError::VmUnsupported);
        }
        self.check_targets()?;

        // Build backend config and create the instance.
        let instance_config = InstanceConfig {
            image: self.config.image.clone(),
            ephemeral: self.config.ephemeral,
            vm: self.config.kind == InstanceKind::Vm,
            secure_boot: self.config.secure_boot,
            cpu: Some(self.config.limits.cpu),
            memory: Some(self.config.limits.memory.clone()),
            disk_size: Some(self.config.limits.disk.clone()),
            processes: Some(self.config.limits.processes),
            disk_priority: self.config.limits.disk_priority,
            memory_enforce: self.config.limits.memory_enforce.clone(),
            security_nesting: self.config.security_nesting,
            devices: self.assemble_devices(),
            description: self.config.description.clone(),
        };

        self.backend
            .create(&self.config.name, &instance_config)
            .await
            .map_err(|e| InstanceError::backend("failed to create instance", e))?;

        // RAII guard -- any failure from here on deletes the instance.
        let guard = InstanceGuard::new(
            self.config.name.clone(),
            Arc::clone(&self.backend),
            self.config.keep,
        );

        let (isolation, ca_cert) = NetworkIsolation::setup(
            &self.config.runtime_dir,
            &self.config.network,
            &self.config.sockets,
            self.secret_provider.as_deref(),
        )
        .await?;

        Ok(Instance {
            backend: self.backend,
            secret_provider: self.secret_provider,
            config: self.config,
            state: Initialized {
                guard,
                isolation,
                ca_cert,
            },
        })
    }

    pub async fn launch(self) -> Result<Instance<IB, Running<IB>>, InstanceError<IB::Error>> {
        self.init().await?.start().await
    }
}

/// Whether celily can place `target`: absolute, no `..`, and clear of
/// [`CELILY_DIR`], neither in it nor above it. Lexical only: a symlink in the
/// guest can still lead there. It catches configuration mistakes, it does not
/// protect the host.
fn check_target(target: &Path) -> Result<(), TargetError> {
    if !target.is_absolute() {
        return Err(TargetError::Relative);
    }
    if target
        .components()
        .any(|component| component == Component::ParentDir)
    {
        return Err(TargetError::ParentDir);
    }
    let celily = Path::new(CELILY_DIR);
    if target.starts_with(celily) || celily.starts_with(target) {
        return Err(TargetError::CelilyDir);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;

    use super::*;
    use crate::backend::mock::MockInstanceBackend;
    use crate::distro::DistroKind;
    use crate::instance::initialized::{INFO_PATH, RELAY_PATH, SOCKETS_DIR};
    use crate::limits::Limits;
    use crate::network::params::NetworkParams;

    fn instance(kind: InstanceKind, mounts: Vec<Mount>) -> Instance<MockInstanceBackend, Prepared> {
        Instance {
            backend: Arc::new(MockInstanceBackend::new()),
            secret_provider: None,
            config: LaunchConfig {
                image: "celily".into(),
                name: "inst".into(),
                kind,
                distro: DistroKind::Arch,
                mounts,
                sockets: Vec::new(),
                extra_devices: vec![Device::Volume {
                    name: "vol".into(),
                    target: "/home/dev/vol".into(),
                    access: crate::mount::AccessMode::ReadOnly,
                }],
                container_uid: 1000,
                container_gid: 1000,
                exec_uid: 1000,
                exec_gid: 1000,
                container_home: "/home/dev".into(),
                security_nesting: false,
                secure_boot: true,
                ephemeral: true,
                keep: false,
                description: "celily run".into(),
                sandbox_info: false,
                limits: Limits::builder().build(),
                network: NetworkParams::builder().build(),
                runtime_dir: "/run/user/1000".into(),
                relay: File::open("/dev/null").unwrap(),
            },
            state: Prepared,
        }
    }

    fn dir_and_file_mounts(dir: &Path, file: &Path) -> Vec<Mount> {
        fs::create_dir(dir).unwrap();
        fs::write(file, b"file").unwrap();
        vec![
            Mount {
                source: dir.to_path_buf(),
                target: "/home/dev/dir".into(),
            },
            Mount {
                source: file.to_path_buf(),
                target: "/home/dev/file".into(),
            },
        ]
    }

    #[test]
    fn assemble_devices_names_mounts_then_extras() {
        let tmp = tempfile::tempdir().unwrap();
        let mounts = dir_and_file_mounts(&tmp.path().join("dir"), &tmp.path().join("file"));
        let inst = instance(InstanceKind::Container, mounts);

        let devices = inst.assemble_devices();
        assert_eq!(
            devices,
            vec![
                (
                    "mount0".into(),
                    Device::Disk {
                        source: tmp.path().join("dir"),
                        target: "/home/dev/dir".into(),
                    }
                ),
                (
                    "mount1".into(),
                    Device::Disk {
                        source: tmp.path().join("file"),
                        target: "/home/dev/file".into(),
                    }
                ),
                ("extra0".into(), inst.config.extra_devices[0].clone()),
            ]
        );
    }

    #[test]
    fn assemble_devices_skips_file_mounts_on_vms_and_keeps_names() {
        let tmp = tempfile::tempdir().unwrap();
        let mounts = dir_and_file_mounts(&tmp.path().join("dir"), &tmp.path().join("file"));
        let inst = instance(InstanceKind::Vm, mounts);

        let devices = inst.assemble_devices();
        assert_eq!(
            devices,
            vec![
                (
                    "mount0".into(),
                    Device::Disk {
                        source: tmp.path().join("dir"),
                        target: "/home/dev/dir".into(),
                    }
                ),
                ("extra0".into(), inst.config.extra_devices[0].clone()),
            ]
        );
    }

    #[test]
    fn check_target_keeps_clear_of_celily_dir() {
        let cases = [
            ("/home/dev/x", Ok(())),
            ("/run/user/1000/bus", Ok(())),
            ("/run/celilyx", Ok(())),
            ("/home/dev/./x", Ok(())),
            ("x", Err(TargetError::Relative)),
            ("~/x", Err(TargetError::Relative)),
            ("/run/x/../celily/x", Err(TargetError::ParentDir)),
            ("/", Err(TargetError::CelilyDir)),
            ("/run", Err(TargetError::CelilyDir)),
            ("/run/celily", Err(TargetError::CelilyDir)),
            ("/run//celily/", Err(TargetError::CelilyDir)),
            (
                "/run/celily/sockets/mount-0.sock",
                Err(TargetError::CelilyDir),
            ),
            (SOCKETS_DIR, Err(TargetError::CelilyDir)),
            (RELAY_PATH, Err(TargetError::CelilyDir)),
            (INFO_PATH, Err(TargetError::CelilyDir)),
        ];
        for (target, expected) in cases {
            assert_eq!(check_target(Path::new(target)), expected, "{target}");
        }
    }

    /// A bad target, here a volume's, stops `init` before the backend is
    /// called.
    #[tokio::test]
    async fn init_refuses_a_bad_target_first() {
        let mut inst = instance(InstanceKind::Container, Vec::new());
        inst.config.extra_devices.push(Device::Volume {
            name: "vol".into(),
            target: "/run/celily/vol".into(),
            access: crate::mount::AccessMode::ReadOnly,
        });
        let backend = Arc::clone(&inst.backend);

        let Err(err) = inst.init().await else {
            panic!("init accepted /run/celily/vol");
        };
        assert!(
            matches!(
                err,
                InstanceError::InvalidTarget {
                    reason: TargetError::CelilyDir,
                    ..
                }
            ),
            "{err}"
        );
        assert!(backend.calls.lock().unwrap().is_empty());
    }
}
