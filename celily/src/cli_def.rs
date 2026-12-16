use std::io;
use std::path::PathBuf;

use clap::Parser;
use clap_complete::Shell;

#[derive(Parser)]
#[command(about = "Launch an ephemeral LXD container for running commands")]
// Flags are bools.
#[allow(clippy::struct_excessive_bools)]
pub struct Args {
    /// Image name to launch [default from config, then "celily"]
    #[arg(long)]
    pub image: Option<String>,

    /// Override the generated instance name
    #[arg(long)]
    pub name: Option<String>,

    /// Keep the instance after exit (implies non-ephemeral)
    #[arg(long)]
    pub keep_instance: bool,

    /// Run as a VM instead of a container [default from config, then false]
    #[arg(long)]
    pub vm: bool,

    /// Mount a host directory into the container: SOURCE:TARGET[:readwrite|readonly]
    #[arg(long = "mount", value_name = "SOURCE:TARGET[:readwrite|readonly]", value_parser = parse_cli_mount)]
    pub cli_mounts: Vec<CliMount>,

    /// CPU limit [default from limits.cpu, then 2]
    #[arg(long)]
    pub cpu: Option<u32>,

    /// Memory limit, e.g. 4GiB [default from limits.memory, then "4GiB"]
    #[arg(long)]
    pub memory: Option<String>,

    /// Root disk size, e.g. 4GiB [default from limits.disk, then "4GiB"]
    #[arg(long)]
    pub disk: Option<String>,

    /// Maximum number of processes, -1 for unlimited [default from
    /// limits.processes, then 1024]
    #[arg(long)]
    pub processes: Option<i32>,

    /// User to exec as inside the container [default from config, then "dev"]
    #[arg(long)]
    pub user: Option<String>,

    /// Exec as root (uid 0) instead of the configured user
    #[arg(long)]
    pub root: bool,

    /// UID of the non-root user inside the container, used for idmaps [default
    /// from config, then 1000]
    #[arg(long)]
    pub container_uid: Option<u32>,

    /// GID of the non-root user's primary group inside the container, used for
    /// idmaps [default from config, then 1000]
    #[arg(long)]
    pub container_gid: Option<u32>,

    /// Set an environment variable in the container (repeatable, overrides
    /// config)
    #[arg(long = "env", value_name = "KEY=VALUE")]
    pub cli_env: Vec<String>,

    /// Forward a host environment variable into the container (repeatable)
    #[arg(long = "pass-env", value_name = "NAME")]
    pub cli_pass_env: Vec<String>,

    /// Target path for the project bind-mount inside the container (tilde expands to
    /// container home) [default: ~/project]
    #[arg(long = "project-target", value_name = "PATH")]
    pub project_target: Option<String>,

    /// Use the named profile of ~/.config/celily/profiles.toml instead of
    /// the one mapped to the current directory
    #[arg(long = "profile", value_name = "NAME")]
    pub profile: Option<String>,

    /// Arguments to run inside the container (pass after --)
    #[arg(last = true, allow_hyphen_values = true, value_name = "ARGS")]
    pub command: Vec<String>,

    /// Enable worktree mode with the given name, on branch celily/NAME
    #[arg(short = 'w', long, value_name = "NAME", value_parser = parse_worktree_name)]
    pub worktree: Option<String>,

    /// Override git user.name for commits made in worktree mode
    #[arg(long, value_name = "NAME")]
    pub worktree_user_name: Option<String>,

    /// Override git user.email for commits made in worktree mode
    #[arg(long, value_name = "EMAIL")]
    pub worktree_user_email: Option<String>,

    /// Mount the project directory into the container (opt-in; default is no
    /// mount). Ignored in worktree mode, which always mounts the project
    /// directory.
    #[arg(long, conflicts_with = "no_mount_project")]
    pub mount_project: bool,

    /// Explicitly disable project directory mount (overrides config).
    /// Conflicts with --mount-project and --worktree.
    #[arg(long, conflicts_with = "mount_project", conflicts_with = "worktree")]
    pub no_mount_project: bool,

    /// Mount the project directory read-write, .git included
    #[arg(long, conflicts_with = "worktree")]
    pub project_readwrite: bool,

    /// Mount the project directory read-only (overrides config)
    #[arg(long, conflicts_with = "project_readwrite")]
    pub no_project_readwrite: bool,
}

/// Generate shell completions and write them to `out`.
#[allow(dead_code)]
pub fn generate_completions(shell: Shell, out: &mut dyn io::Write) {
    let mut cmd = <Args as clap::CommandFactory>::command();
    let name = cmd.get_name().to_owned();
    clap_complete::generate(shell, &mut cmd, &name, out);
}

/// Parse a `--worktree` name.
///
/// The name ends up in a container path, a git remote name, and an `ext::`
/// URL, so it is restricted to ASCII alphanumerics, `.`, `_` and `-`, and
/// must not start with `.` or `-`.
pub fn parse_worktree_name(s: &str) -> Result<String, String> {
    let valid_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    match s.chars().next() {
        Some(first) if first != '.' && first != '-' && s.chars().all(valid_char) => {
            Ok(s.to_owned())
        },
        _ => Err(format!(
            "invalid worktree name '{s}': use ASCII letters, digits, '.', '_' or '-', not \
             starting with '.' or '-'"
        )),
    }
}

/// A `--mount` argument. Not celily-lib's `Mount`: build.rs includes this
/// file, and celily-lib as a build-dependency would build its whole tree a
/// second time in release builds.
#[derive(Clone, Debug)]
pub struct CliMount {
    pub source: PathBuf,
    pub target: PathBuf,
    pub readwrite: bool,
}

/// Parse a `--mount` argument of the form `SOURCE:TARGET[:readwrite|readonly]`.
pub fn parse_cli_mount(s: &str) -> Result<CliMount, String> {
    let parts: Vec<&str> = s.splitn(3, ':').collect();
    if parts.len() < 2 {
        return Err(format!("expected 'source:target[:readwrite|readonly]', got '{s}'"));
    }
    let readwrite = match parts.get(2) {
        None | Some(&"readonly") => false,
        Some(&"readwrite") => true,
        Some(flag) => {
            return Err(format!(
                "invalid mount flag '{flag}': expected readwrite or readonly"
            ));
        },
    };
    Ok(CliMount {
        source: PathBuf::from(parts[0]),
        target: PathBuf::from(parts[1]),
        readwrite,
    })
}
