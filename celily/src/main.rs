mod cli;
mod config;
mod context;
mod git_remote;
mod util;
mod validate;

use std::env;
use std::fs::File;
use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use celily_lib::backend::lxd::LxcBackend;
use celily_lib::{ExecStdio, Instance, Limits, NetworkParams, SecretProvider};
use clap::Parser;
use tracing::info;
use tracing::level_filters::LevelFilter;

use crate::cli::Args;
use crate::config::BackendKind;
use crate::context::{resolve_context, resolve_git_identity, runtime_dir};
use crate::git_remote::SandboxRemote;

/// Top-level application logic: load config, resolve context, build
/// the isolated environment via the library, then run the command.
#[expect(
    clippy::too_many_lines,
    reason = "every step of a run in one place, to split with resolve_context"
)]
async fn run() -> anyhow::Result<i32> {
    // stdout belongs to the command: piped output (e.g. JSONL) must not
    // carry celily's own messages.
    let logs = tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::builder()
                .with_default_directive(LevelFilter::WARN.into())
                .from_env_lossy(),
        );
    // Colors only on a terminal, where NO_COLOR still applies: no escape
    // codes in a journal or a log file.
    if io::stderr().is_terminal() {
        logs.init();
    } else {
        logs.with_ansi(false).init();
    }

    let args = Args::parse();

    // Before anything exists: without it, the instance cannot reach the proxy.
    let relay = open_relay()?;

    let cwd = env::current_dir().context("failed to get current directory")?;

    let cfg = match args.profile {
        Some(ref profile) => crate::config::Config::load_with_profile(profile)?,
        None => crate::config::Config::load_for_dir(&cwd)?,
    };

    let home = PathBuf::from(env::var("HOME").context("$HOME is not set")?);
    let home_canon = home
        .canonicalize()
        .context("failed to canonicalize $HOME")?;
    let config_dir = crate::config::config_dir();
    let runtime_dir = runtime_dir(env::var_os("XDG_RUNTIME_DIR"))?;

    let ctx = resolve_context(
        &args,
        &cfg,
        &cwd,
        &home,
        &home_canon,
        &config_dir,
        &runtime_dir,
        &cfg.allowed_dirs,
        &cfg.allowed_files,
        &cfg.allowed_sockets,
    )?;

    let distro_kind = cfg.distro.context("distro is required")?;

    // Worktree preconditions are checked on the host before anything is
    // launched, so a misconfigured repository fails fast.
    let worktree = if let Some(ref worktree_name) = args.worktree {
        // A fixed namespace: the sandbox remote force-updates this branch.
        let branch_name = format!("celily/{worktree_name}");
        crate::validate::validate_worktree_preconditions(&cwd, &branch_name).await?;
        let identity = resolve_git_identity(&args, &cfg.worktree, &cwd).await?;
        Some((worktree_name.clone(), branch_name, identity))
    } else {
        None
    };

    info!(
        name = %ctx.name, image = %ctx.image, kind = ?ctx.kind,
        "building instance"
    );

    // Resolve and verify the secret provider.
    let secret_provider: Option<Box<dyn SecretProvider<Error = celily_lib::SecretError>>> =
        if let Some(provider) = cfg.secret_provider {
            let provider = provider.resolve();
            provider.check_available().await?;
            Some(provider)
        } else {
            None
        };

    // Build library types from resolved config + CLI.
    let limits = Limits::builder()
        .cpu(ctx.cpu)
        .memory(ctx.memory.clone())
        .disk(ctx.disk.clone())
        .processes(ctx.processes)
        .maybe_disk_priority(ctx.disk_priority)
        .maybe_memory_enforce(ctx.memory_enforce.clone())
        .build();

    let network = NetworkParams::builder()
        .allow(ctx.network_allow.clone())
        .build();

    // --- Build and initialize the isolated environment ---
    let mut lxc = match cfg.backend.kind.unwrap_or(BackendKind::Lxd) {
        BackendKind::Lxd => LxcBackend::lxd(),
        BackendKind::Incus => LxcBackend::incus(),
    };

    lxc.project = cfg.backend.project.clone();
    lxc.pool = cfg
        .backend
        .pool
        .clone()
        .unwrap_or_else(|| "default".to_string());

    let prepared = Instance::prepare()
        .backend(Arc::new(lxc))
        .image(ctx.image.clone())
        .name(ctx.name.clone())
        .kind(ctx.kind)
        .distro(distro_kind)
        .limits(limits)
        .network(network)
        .runtime_dir(runtime_dir)
        .relay(relay)
        .mounts(ctx.mounts.clone())
        .sockets(ctx.sockets.clone())
        .maybe_secret_provider(secret_provider)
        .container_uid(ctx.container_uid)
        .container_gid(ctx.container_gid)
        .exec_uid(ctx.exec_uid)
        .exec_gid(ctx.exec_gid)
        .container_home(ctx.container_home.clone())
        .security_nesting(ctx.security_nesting)
        .secure_boot(ctx.secure_boot)
        .ephemeral(ctx.ephemeral)
        .keep(!ctx.ephemeral)
        .description(ctx.description.clone())
        .sandbox_info(ctx.sandbox_info)
        .extra_devices(ctx.extra_devices.clone())
        .build();

    let initialized = prepared.init().await?;

    let running = initialized.start().await?;

    // --- Prepare environment ---
    // Proxy env vars are injected by exec() at highest priority.
    let mut env_map = ctx.env_map.clone();

    // Pre-run scripts, in merge order (default first). Already trimmed and
    // non-empty. The first failure aborts the run. Off the command's stdin
    // and stdout: a consumer's first input or a JSONL stream stays intact.
    for script in &cfg.pre_run {
        let code = running
            .exec(
                &[
                    "sh".into(),
                    "-c".into(),
                    PRE_RUN.into(),
                    "sh".into(),
                    script.clone(),
                ],
                &env_map,
                Some(&ctx.project_dir),
                ExecStdio::Setup,
            )
            .await?;
        if code != 0 {
            return Ok(code);
        }
    }

    // Resolve the command to run -- CLI args as-is, or sh -l if none given.
    let raw_command: Vec<String> = if args.command.is_empty() {
        vec!["sh".into(), "-l".into()]
    } else {
        args.command.clone()
    };

    // --- Worktree or direct execution ---
    let code = if let Some((worktree_name, branch_name, (git_name, git_email))) = worktree {
        env_map.insert("GIT_AUTHOR_NAME".into(), git_name.clone());
        env_map.insert("GIT_AUTHOR_EMAIL".into(), git_email.clone());
        env_map.insert("GIT_COMMITTER_NAME".into(), git_name);
        env_map.insert("GIT_COMMITTER_EMAIL".into(), git_email);

        // Pass worktree parameters via environment variables.
        // The script reads these instead of interpolating them into
        // shell source, avoiding injection surface and making the
        // script independently lintable with shellcheck/shfmt.
        env_map.insert("CELILY_WORKTREE_BRANCH".into(), branch_name.clone());
        env_map.insert("CELILY_WORKTREE_NAME".into(), worktree_name.clone());
        env_map.insert(
            "CELILY_WORKTREE_PROJECT".into(),
            ctx.project_dir.to_string_lossy().into_owned(),
        );

        let init_script = include_str!("../share/worktree-init.sh");

        let mut full_cmd: Vec<String> = vec![
            "sh".into(),
            "-c".into(),
            init_script.to_string(),
            "--".into(),
        ];
        full_cmd.extend(raw_command);

        // The worktree lives at $HOME/<name> in the instance (see the
        // script). Commits reach the host only when the user fetches.
        let remote = SandboxRemote::new(
            &branch_name,
            &ctx.container_home.join(&worktree_name),
            |cmd| running.exec_argv(cmd, &ctx.container_home),
        )?;
        remote.register(&cwd).await?;
        info!(
            "fetch the sandbox's commits with: git fetch {}",
            remote.name()
        );

        let result = running
            .exec(
                &full_cmd,
                &env_map,
                Some(&ctx.project_dir),
                ExecStdio::Inherit,
            )
            .await;
        remote.unregister(&cwd).await;
        result?
    } else {
        running
            .exec(
                &raw_command,
                &env_map,
                Some(&ctx.project_dir),
                ExecStdio::Inherit,
            )
            .await?
    };

    // Instance dropped here (lxc delete), then the proxy stopped.
    // Guaranteed by Instance<Running>'s field declaration order.
    drop(running);
    Ok(code)
}

/// Runs the `pre_run` script given as `$1`: from a file, for its shebang. An
/// argument, not a heredoc, so that no line of the script can end it.
const PRE_RUN: &str = "f=$(mktemp) && printf '%s\\n' \"$1\" > \"$f\" && chmod +x \"$f\" && \
                       \"$f\"; rc=$?; rm -f \"$f\"; exit $rc";

/// The `celily-relay` binary, run in the instance: the one next to celily's
/// own (symlinks resolved), as cargo builds them. Opened, not read: its bytes
/// are only needed while the instance starts, to push it.
///
/// Ceiling: a package has to install both in one directory. Upgrade path, if
/// one wants e.g. `/usr/lib/celily/`: a build-time path, this as fallback.
fn open_relay() -> anyhow::Result<File> {
    let path = env::current_exe()
        .context("failed to locate the celily binary")?
        .with_file_name("celily-relay");
    File::open(&path).with_context(|| format!("failed to open {}", path.display()))
}

#[tokio::main]
async fn main() {
    match run().await {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            tracing::error!("{:#}", e);
            std::process::exit(1);
        },
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    /// The script keeps its shebang, and its own heredoc: the delimiter the
    /// wrapper's used to be.
    #[test]
    fn pre_run_runs_the_whole_script() {
        let script = "#!/bin/sh\ncat <<'CELILY_EOF'\ninner\nCELILY_EOF\nexit 3";
        let out = Command::new("sh")
            .args(["-c", PRE_RUN, "sh", script])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "inner\n");
        assert_eq!(out.status.code(), Some(3));
    }
}
