use std::process::{Command, Output};
use std::time::Instant;

use tracing::trace;

// -------------------------------------------------------------------
// CommandError
// -------------------------------------------------------------------

/// Error returned by [`CommandExt`] methods when a command fails.
#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    /// The command could not be spawned (e.g. binary not found).
    #[error("failed to spawn command: {0}")]
    Io(#[from] std::io::Error),
    /// The command ran but exited with a non-zero code.
    ///
    /// `argv` is a backtick-quoted representation of the program and
    /// arguments.
    #[error("command {argv} exited with code {code:?}{}", .stderr.as_ref().map_or_else(String::new, |s| format!("\nstderr: {s}")))]
    NonZero {
        argv: String,
        code: Option<i32>,
        stderr: Option<String>,
    },
}

// -------------------------------------------------------------------
// CommandExt
// -------------------------------------------------------------------

/// Extension methods for `std::process::Command`.
pub trait CommandExt {
    /// Run, discarding stdout. On non-zero exit, returns
    /// [`CommandError::NonZero`] carrying stderr.
    fn run(&mut self) -> Result<(), CommandError>;
}

impl CommandExt for Command {
    fn run(&mut self) -> Result<(), CommandError> {
        let argv = super::argv_string(self);
        let t = Instant::now();
        let output = self.output()?;
        trace!("{argv} ({:.2?})", t.elapsed());
        check(argv, output).map(drop)
    }
}

// -------------------------------------------------------------------
// helpers
// -------------------------------------------------------------------

/// `output` of the command `argv` if it succeeded, else
/// [`CommandError::NonZero`] carrying its non-empty stderr.
pub(crate) fn check(argv: String, output: Output) -> Result<Output, CommandError> {
    if output.status.success() {
        return Ok(output);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = stderr.trim();
    Err(CommandError::NonZero {
        argv,
        code: output.status.code(),
        stderr: (!stderr.is_empty()).then(|| stderr.to_owned()),
    })
}

// -------------------------------------------------------------------
// tests
// -------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    // ---- CommandExt::run ----

    #[test]
    fn run_success() {
        Command::new("true").run().expect("true should succeed");
    }

    #[test]
    fn run_failure_empty_stderr() {
        let err = Command::new("false").run().unwrap_err();
        let CommandError::NonZero { code, stderr, .. } = err else {
            panic!("expected CommandError::NonZero, got {err:?}");
        };
        assert_eq!(code, Some(1));
        assert!(
            stderr.is_none(),
            "empty stderr should be None, got {stderr:?}"
        );
    }

    #[test]
    fn run_failure_captures_stderr() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo 'bang' >&2; exit 2"]);
        let err = cmd.run().unwrap_err();
        let CommandError::NonZero { code, stderr, .. } = err else {
            panic!("expected CommandError::NonZero, got {err:?}");
        };
        assert_eq!(code, Some(2));
        assert_eq!(stderr.as_deref(), Some("bang"));
    }

    #[test]
    fn run_io_error() {
        let err = Command::new("/no/such/binary").run().unwrap_err();
        assert!(
            matches!(err, CommandError::Io(_)),
            "expected CommandError::Io, got {err:?}"
        );
    }

    #[test]
    fn run_failure_includes_argv_in_display() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exit 5"]);
        let err = cmd.run().unwrap_err();
        assert_eq!(
            err.to_string(),
            "command `sh -c exit 5` exited with code Some(5)"
        );
    }

    #[test]
    fn run_failure_argv_no_args() {
        let err = Command::new("false").run().unwrap_err();
        assert_eq!(err.to_string(), "command `false` exited with code Some(1)");
    }
}
