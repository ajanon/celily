use std::collections::HashMap;
use std::env;
use std::ffi::OsString;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use celily_lib::{Device, InstanceKind, Mount, NetworkRule, SocketMount};

use crate::cli::Args;
use crate::config::network::ConfigNetworkRule;
use crate::config::{Config, WorktreeConfig};
use crate::util::{expand_tilde, git_config, instance_name, is_valid_username};
use crate::validate::{
    ValidatedSource,
    canonicalize_in_home,
    forbidden_paths,
    validate_mount_source,
};

/// Connections a socket mount forwards at once: the default, and the most
/// `max_connections` may ask for.
pub const MAX_CONNECTIONS: NonZeroUsize = NonZeroUsize::new(64).unwrap();

/// All configuration and runtime state resolved from CLI args, config files,
/// and host environment before launching the LXD instance.
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent switches, each passed on to its own builder call"
)]
pub struct RunContext {
    pub image: String,
    pub kind: InstanceKind,
    pub cpu: u32,
    pub memory: String,
    pub disk: String,
    pub processes: i32,
    pub disk_priority: Option<u32>,
    pub memory_enforce: Option<String>,
    pub exec_uid: u32,
    pub exec_gid: u32,
    pub container_uid: u32,
    pub container_gid: u32,
    pub project_dir: PathBuf,
    pub container_home: PathBuf,
    pub mounts: Vec<Mount>,
    pub sockets: Vec<SocketMount>,
    pub env_map: HashMap<String, String>,
    pub name: String,
    pub ephemeral: bool,
    pub description: String,
    /// Network allow rules from config.
    pub network_allow: Vec<NetworkRule>,
    /// Enable security.nesting (required for snapd, Docker, etc.).
    pub security_nesting: bool,
    /// Disable UEFI secure boot for VMs. Ignored on containers.
    /// Default: true (LXD default).
    pub secure_boot: bool,
    /// Write `/run/celily/info.json` in the instance.
    pub sandbox_info: bool,
    /// Pre-built extra devices (volumes) from config.
    pub extra_devices: Vec<Device>,
}

/// The user's runtime directory, from `$XDG_RUNTIME_DIR` (`value`),
/// canonical. Required, and absolute: an empty or relative one would put
/// celily's private directory (the proxy CA) under the current directory,
/// and match every socket in the mount checks. No fallback: a directory
/// that is not the session's may not be the user's either.
pub fn runtime_dir(value: Option<OsString>) -> Result<PathBuf> {
    let path = PathBuf::from(value.context("$XDG_RUNTIME_DIR is not set")?);
    if !path.is_absolute() {
        bail!(
            "$XDG_RUNTIME_DIR must be absolute, got {:?}",
            path.display().to_string()
        );
    }
    path.canonicalize()
        .with_context(|| format!("cannot resolve $XDG_RUNTIME_DIR {}", path.display()))
}

/// Resolve CLI args, config, and host state into a [`RunContext`].
///
/// Validates all mount sources against `allowed_dirs`/`allowed_files`/
/// `allowed_sockets`, the forbidden-path list, and the `$HOME` boundary
/// (`$XDG_RUNTIME_DIR` too, for a socket) before returning.
#[expect(
    clippy::too_many_lines,
    clippy::too_many_arguments,
    reason = "resolves every setting in one place, to split per concern"
)]
pub fn resolve_context(
    args: &Args,
    cfg: &Config,
    cwd: &Path,
    home: &Path,
    home_canon: &Path,
    config_dir: &Path,
    runtime_dir: &Path,
    allowed_dirs: &[PathBuf],
    allowed_files: &[PathBuf],
    allowed_sockets: &[PathBuf],
) -> Result<RunContext> {
    let image = args
        .image
        .clone()
        .or(cfg.image.clone())
        .unwrap_or_else(|| "celily".to_string());
    let kind = if args.vm {
        InstanceKind::Vm
    } else {
        cfg.kind.unwrap_or_default()
    };
    let cpu = args.cpu.or(cfg.limits.cpu).unwrap_or(2);
    let memory = args
        .memory
        .clone()
        .or(cfg.limits.memory.clone())
        .unwrap_or_else(|| "4GiB".to_string());
    let disk = args
        .disk
        .clone()
        .or(cfg.limits.disk.clone())
        .unwrap_or_else(|| "4GiB".to_string());
    let processes = args.processes.or(cfg.limits.processes).unwrap_or(1024);
    let disk_priority = cfg.limits.disk_priority;
    let memory_enforce = cfg.limits.memory_enforce.clone();

    let container_uid = args.container_uid.or(cfg.container_uid).unwrap_or(1000);
    let container_gid = args.container_gid.or(cfg.container_gid).unwrap_or(1000);
    let user_name = args
        .user
        .clone()
        .or(cfg.user.clone())
        .unwrap_or_else(|| "dev".to_string());
    if !is_valid_username(&user_name) && !args.root {
        bail!(
            "invalid username '{user_name}': must match [a-z_][a-z0-9_-]* and be <=32 characters"
        );
    }
    let exec_uid: u32 = if args.root { 0 } else { container_uid };
    let exec_gid: u32 = if args.root { 0 } else { container_gid };

    let container_home = if args.root {
        PathBuf::from("/root")
    } else {
        PathBuf::from(format!("/home/{user_name}"))
    };
    let project_target_str = args
        .project_target
        .clone()
        .or_else(|| cfg.project_target.clone())
        .unwrap_or_else(|| "~/project".to_string());

    let project_target = expand_tilde(Path::new(&project_target_str), &container_home);

    // --- Worktree / mount-project resolution ---
    let worktree_enabled = args.worktree.is_some();

    // Project mount: CLI flags take priority, then config, with a default
    // of false (no mount). Worktree mode forces it on regardless.
    let mount_project = worktree_enabled
        || args.mount_project
        || (!args.no_mount_project && cfg.mount_project.unwrap_or(false));

    let effective_cwd = if mount_project {
        project_target.clone()
    } else {
        container_home.clone()
    };

    // Bind mounts and sockets alike: their type on disk tells them apart.
    // Each with its max_connections, sockets only: checked once the type is
    // known.
    let mut requested: Vec<(Mount, Option<NonZeroUsize>)> = Vec::new();
    if mount_project {
        let project = Mount {
            source: cwd.to_path_buf(),
            target: project_target.clone(),
        };
        requested.push((project, None));
    }

    requested.extend(cfg.mounts.iter().map(|m| {
        let mount = Mount {
            source: expand_tilde(&m.source, home),
            target: expand_tilde(&m.target, &container_home),
        };
        (mount, m.max_connections)
    }));
    requested.extend(args.cli_mounts.iter().map(|m| {
        let mount = Mount {
            source: expand_tilde(&m.source, home),
            target: expand_tilde(&m.target, &container_home),
        };
        (mount, None)
    }));

    // Pre-canonicalize allowlists once so validate_mount_source doesn't
    // re-canonicalize them for every mount. Missing entries are skipped -
    // mounting them fails anyway. An entry going through a symlink under
    // $HOME is an error, not a skip: see canonicalize_in_home.
    let canonicalize_allowlist = |key: &str, entries: &[PathBuf]| -> Result<Vec<PathBuf>> {
        let mut canonical = Vec::new();
        for entry in entries {
            let entry = expand_tilde(entry, home);
            if !entry.exists() {
                tracing::warn!(
                    "{key} entry '{}' skipped: missing or inaccessible",
                    entry.display(),
                );
                continue;
            }
            canonical.push(
                canonicalize_in_home(&entry, home_canon)
                    .with_context(|| format!("invalid {key} entry"))?,
            );
        }
        Ok(canonical)
    };
    let canon_allowed_dirs = canonicalize_allowlist("allowed_dirs", allowed_dirs)?;
    let canon_allowed_files = canonicalize_allowlist("allowed_files", allowed_files)?;
    let canon_allowed_sockets = canonicalize_allowlist("allowed_sockets", allowed_sockets)?;
    // One list per path: the list is the type the user approved it as.
    let lists = [
        ("allowed_dirs", &canon_allowed_dirs),
        ("allowed_files", &canon_allowed_files),
        ("allowed_sockets", &canon_allowed_sockets),
    ];
    for (index, (key, list)) in lists.iter().enumerate() {
        for (other_key, other) in &lists[index + 1..] {
            if let Some(both) = list.iter().find(|path| other.contains(path)) {
                bail!(
                    "{} is in both {key} and {other_key}: list it once, under its type",
                    both.display(),
                );
            }
        }
    }

    let forbidden = forbidden_paths(home_canon, config_dir, runtime_dir)?;
    let mut mounts = Vec::new();
    let mut sockets = Vec::new();
    for (mount, max_connections) in requested {
        let source = validate_mount_source(
            &mount.source,
            home_canon,
            runtime_dir,
            &forbidden,
            &canon_allowed_dirs,
            &canon_allowed_files,
            &canon_allowed_sockets,
        )?;
        match source {
            ValidatedSource::Bind(source) => {
                if max_connections.is_some() {
                    bail!(
                        "{}: max_connections is for sockets, not directories or files",
                        mount.source.display(),
                    );
                }
                mounts.push(Mount {
                    source,
                    target: mount.target,
                });
            },
            ValidatedSource::Forward(source) => {
                let max_connections = max_connections.unwrap_or(MAX_CONNECTIONS);
                if max_connections > MAX_CONNECTIONS {
                    bail!(
                        "{}: max_connections is at most {MAX_CONNECTIONS}, got {max_connections}",
                        mount.source.display(),
                    );
                }
                sockets.push(SocketMount {
                    source,
                    target: mount.target,
                    max_connections,
                });
            },
        }
    }

    let mut env_map: HashMap<String, String> = cfg.env.clone();
    for name in cfg.pass_env.iter().chain(args.cli_pass_env.iter()) {
        if let Ok(val) = env::var(name) {
            env_map.insert(name.clone(), val);
        } else {
            tracing::warn!(
                var = %name,
                "pass_env variable is not set on the host; environment will fall back to static env or be empty",
            );
        }
    }
    for kv in &args.cli_env {
        let (k, v) = kv
            .split_once('=')
            .with_context(|| format!("invalid --env value '{kv}', expected KEY=VALUE"))?;
        env_map.insert(k.to_string(), v.to_string());
    }

    let name = args
        .name
        .clone()
        .unwrap_or_else(|| instance_name(cwd, home, &image, &uuid::Uuid::new_v4()));
    let ephemeral = !args.keep_instance;
    let description = format!("celily run ({image} at {})", cwd.display());

    let network_allow: Vec<NetworkRule> = cfg
        .network
        .allow
        .iter()
        .cloned()
        .map(ConfigNetworkRule::into_library)
        .collect::<Result<Vec<_>, _>>()?;
    let security_nesting = cfg.security_nesting.unwrap_or(false);
    let secure_boot = cfg.secure_boot.unwrap_or(true);
    let sandbox_info = cfg.sandbox_info.unwrap_or(false);

    let extra_devices: Vec<Device> = cfg
        .volumes
        .iter()
        .map(|volume| Device::Volume {
            name: volume.name.clone(),
            target: expand_tilde(&volume.target, &container_home),
            access: volume.access,
        })
        .collect();

    Ok(RunContext {
        image,
        kind,
        cpu,
        memory,
        disk,
        processes,
        disk_priority,
        memory_enforce,
        exec_uid,
        exec_gid,
        container_uid,
        container_gid,
        project_dir: effective_cwd,
        container_home,
        mounts,
        sockets,
        env_map,
        name,
        ephemeral,
        description,
        network_allow,
        security_nesting,
        secure_boot,
        sandbox_info,
        extra_devices,
    })
}

/// Resolve the git identity for commits made in worktree mode.
///
/// Priority: `--worktree-user-name`/`--worktree-user-email` CLI flags >
/// `[worktree].user_name`/`user_email` config > host project's git
/// config (`git config user.name` / `git config user.email`).
///
/// Returns an error if no identity can be resolved.
pub async fn resolve_git_identity(
    args: &Args,
    wc: &WorktreeConfig,
    project_dir: &Path,
) -> Result<(String, String)> {
    let user_name = if let Some(name) = args.worktree_user_name.clone() {
        Some(name)
    } else if let Some(name) = wc.user_name.clone() {
        Some(name)
    } else {
        git_config(project_dir, &["user.name"]).await
    }
    .context(
        "worktree mode requires user.name; set it in [worktree], --worktree-user-name, or the \
         host git config",
    )?;

    let user_email = if let Some(email) = args.worktree_user_email.clone() {
        Some(email)
    } else if let Some(email) = wc.user_email.clone() {
        Some(email)
    } else {
        git_config(project_dir, &["user.email"]).await
    }
    .context(
        "worktree mode requires user.email; set it in [worktree], --worktree-user-email, or the \
         host git config",
    )?;

    Ok((user_name, user_email))
}

#[cfg(test)]
mod tests {
    use celily_lib::AccessMode;
    use clap::Parser;

    use super::*;

    /// Not mounted by default; --mount-project and worktree mode mount it.
    #[test]
    fn project_mount() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let (project, config_dir) = (home.join("project"), home.join(".config"));
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();
        let sources = |cli: &[&str]| {
            let args = Args::try_parse_from([&["celily"], cli].concat()).unwrap();
            let ctx = resolve_context(
                &args,
                &Config::default(),
                &project,
                &home,
                &home,
                &config_dir,
                &home,
                std::slice::from_ref(&project),
                &[],
                &[],
            )
            .unwrap();
            ctx.mounts.into_iter().map(|m| m.source).collect::<Vec<_>>()
        };
        assert_eq!(sources(&[]), Vec::<PathBuf>::new());
        assert_eq!(sources(&["--mount-project"]), [project.as_path()]);
        assert_eq!(sources(&["-w", "foo"]), [project.as_path()]);
    }

    /// Unset, empty or relative: refused, never resolved against the cwd.
    #[test]
    fn runtime_dir_is_absolute() {
        let tmp = tempfile::tempdir().unwrap();
        let canonical = tmp.path().canonicalize().unwrap();
        let err = |value: Option<&str>| runtime_dir(value.map(OsString::from)).unwrap_err();

        assert!(err(None).to_string().contains("not set"));
        assert!(err(Some("")).to_string().contains("must be absolute"));
        assert!(err(Some("run")).to_string().contains("must be absolute"));
        let dotted = canonical.join(".").into_os_string();
        assert_eq!(runtime_dir(Some(dotted)).unwrap(), canonical);
    }

    /// A path in two allowlists is refused, written differently or not.
    #[test]
    fn a_path_is_in_one_allowlist() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let config_dir = home.join(".config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let args = Args::try_parse_from(["celily"]).unwrap();

        let refusal = |dirs: &[PathBuf], files: &[PathBuf], sockets: &[PathBuf]| {
            resolve_context(
                &args,
                &Config::default(),
                &home,
                &home,
                &home,
                &config_dir,
                &home,
                dirs,
                files,
                sockets,
            )
            .err()
            .unwrap()
            .to_string()
        };
        let listed = std::slice::from_ref(&config_dir);
        let written_otherwise = &[home.join("./.config")];

        let err = refusal(listed, written_otherwise, &[]);
        assert!(
            err.contains("in both allowed_dirs and allowed_files"),
            "{err}"
        );
        let err = refusal(&[], listed, written_otherwise);
        assert!(
            err.contains("in both allowed_files and allowed_sockets"),
            "{err}"
        );
    }

    /// Sockets are told from bind mounts by their type on disk, wherever
    /// they are requested, and forward the default number of connections.
    #[test]
    fn socket_mounts() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let config_dir = home.join(".config");
        let dir = home.join("dir");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (home.join("a.sock"), home.join("b.sock"));
        let _a = std::os::unix::net::UnixListener::bind(&a).unwrap();
        let _b = std::os::unix::net::UnixListener::bind(&b).unwrap();
        let cfg: Config = toml::from_str(&format!(
            "[[mounts]]\nsource = \"{}\"\ntarget = \"~/a.sock\"\n\n[[mounts]]\nsource = \
             \"{}\"\ntarget = \"/d\"",
            a.display(),
            dir.display(),
        ))
        .unwrap();
        let mount_b = format!("--mount={}:/run/b.sock", b.display());
        let args = Args::try_parse_from(["celily", &mount_b]).unwrap();

        let ctx = resolve_context(
            &args,
            &cfg,
            &home,
            &home,
            &home,
            &config_dir,
            &home,
            std::slice::from_ref(&dir),
            &[],
            &[a.clone(), b.clone()],
        )
        .unwrap();

        let mounts: Vec<_> = ctx
            .mounts
            .iter()
            .map(|m| (&m.source, m.target.to_str().unwrap()))
            .collect();
        assert_eq!(mounts, [(&dir, "/d")]);
        let sockets: Vec<_> = ctx
            .sockets
            .iter()
            .map(|s| (&s.source, s.target.to_str().unwrap(), s.max_connections))
            .collect();
        assert_eq!(
            sockets,
            [
                (&a, "/home/dev/a.sock", MAX_CONNECTIONS),
                (&b, "/run/b.sock", MAX_CONNECTIONS)
            ]
        );
    }

    /// `max_connections`: 1 to [`MAX_CONNECTIONS`], on a socket only.
    #[test]
    fn max_connections() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let config_dir = home.join(".config");
        let dir = home.join("dir");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let socket = home.join("a.sock");
        let _socket = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let args = Args::try_parse_from(["celily"]).unwrap();
        let mount = |source: &Path, max: usize| {
            format!(
                "[[mounts]]\nsource = \"{}\"\ntarget = \"/t\"\nmax_connections = {max}",
                source.display(),
            )
        };
        let resolve = |source: &Path, max: usize| {
            let cfg: Config = toml::from_str(&mount(source, max)).unwrap();
            resolve_context(
                &args,
                &cfg,
                &home,
                &home,
                &home,
                &config_dir,
                &home,
                std::slice::from_ref(&dir),
                &[],
                std::slice::from_ref(&socket),
            )
            .map(|ctx| ctx.sockets[0].max_connections.get())
            .map_err(|err| err.to_string())
        };

        assert_eq!(resolve(&socket, 1), Ok(1));
        assert_eq!(resolve(&socket, 64), Ok(64));
        let err = resolve(&socket, 65).unwrap_err();
        assert!(err.contains("at most 64, got 65"), "{err}");
        let err = resolve(&dir, 2).unwrap_err();
        assert!(err.contains("max_connections is for sockets"), "{err}");
        assert!(toml::from_str::<Config>(&mount(&socket, 0)).is_err());
    }

    /// Volumes become devices, read-only by default, targets expanded like
    /// mount targets.
    #[test]
    fn volumes_are_devices() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let config_dir = home.join(".config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let cfg: Config = toml::from_str(
            r#"
[[volumes]]
name = "pi-sessions"
target = "~/.pi/agent/sessions"
access = "readwrite"

[[volumes]]
name = "archive"
target = "/mnt/archive"
"#,
        )
        .unwrap();
        let args = Args::try_parse_from(["celily"]).unwrap();
        let ctx = resolve_context(
            &args,
            &cfg,
            &home,
            &home,
            &home,
            &config_dir,
            &home,
            &[],
            &[],
            &[],
        )
        .unwrap();
        let volumes: Vec<_> = ctx
            .extra_devices
            .iter()
            .map(|device| {
                let Device::Volume {
                    name,
                    target,
                    access,
                } = device
                else {
                    panic!("not a volume: {device:?}");
                };
                (name.as_str(), target.to_str().unwrap(), *access)
            })
            .collect();
        assert_eq!(
            volumes,
            [
                (
                    "pi-sessions",
                    "/home/dev/.pi/agent/sessions",
                    AccessMode::ReadWrite
                ),
                ("archive", "/mnt/archive", AccessMode::ReadOnly),
            ]
        );
    }
}
