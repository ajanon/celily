//! The processes of celily's relays. `celily-relay` runs in the instance,
//! listening on the guest's loopback, and passes what it receives to celily
//! over a mounted unix socket. celily runs it through `lxc exec` and holds
//! its stdin open: the relay ends with it.

use std::io;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::task::JoinHandle;
use tracing::{info, warn};

/// How long the relay gets to listen, `lxc exec` included.
const READY_TIMEOUT: Duration = Duration::from_secs(10);

/// The relay's line on stderr once it listens, before the address.
const READY: &[u8] = b"listening on ";

/// The longest line of the relay's stderr held in memory. The instance writes
/// there (guest root can, through `/proc/<pid>/fd/2`): a line that never ends
/// would otherwise grow without bound on the host. The relay's own lines are
/// far shorter; a longer one is logged in pieces.
const MAX_LINE: u64 = 1024;

/// What a relay serves in the instance.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Service {
    /// Name resolution. The relay is connected to the DNS filter once it
    /// listens.
    Dns,
    /// The HTTP proxy, for clients that reach it over TCP.
    Http,
}

impl Service {
    /// The relay's name, in errors and logs.
    fn name(self) -> &'static str {
        match self {
            Self::Dns => "DNS relay",
            Self::Http => "HTTP relay",
        }
    }

    /// What the instance loses when the relay stops.
    fn loss(self) -> &'static str {
        match self {
            Self::Dns => "names no longer resolve in the instance",
            Self::Http => "the instance no longer reaches the HTTP proxy",
        }
    }
}

/// Errors that can occur when starting a relay.
#[derive(Debug, thiserror::Error)]
pub enum RelayError {
    /// An I/O error with context describing the operation that failed.
    #[error("{context}: {source}")]
    Io { context: String, source: io::Error },

    /// The relay did not say it listens in time.
    #[error("the {relay} did not listen within {} s", READY_TIMEOUT.as_secs())]
    Timeout { relay: &'static str },

    /// The relay ended before it listened. Its stderr is in the log.
    #[error("the {relay} stopped before listening ({status})")]
    Exited {
        relay: &'static str,
        status: ExitStatus,
    },
}

impl RelayError {
    fn io(context: String, source: io::Error) -> Self {
        Self::Io { context, source }
    }
}

/// RAII guard for a relay of one instance.
///
/// Dropping it kills the process celily runs it with (`lxc exec`), without
/// logging its end: drop it before the instance is deleted.
pub struct Relay {
    task: JoinHandle<()>,
}

impl Relay {
    /// Run `command`, the `service` relay in the instance, until it says it
    /// listens.
    ///
    /// Past that point nothing is an error: the relay's stderr goes to the
    /// log, and so does its end, after which the instance loses `service`.
    /// It is not restarted: a relay that failed once would likely fail again.
    pub(crate) async fn start(service: Service, mut command: Command) -> Result<Self, RelayError> {
        let relay = service.name();
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| RelayError::io(format!("failed to start the {relay}"), e))?;
        let (Some(stdin), Some(stderr)) = (child.stdin.take(), child.stderr.take()) else {
            unreachable!("both were piped");
        };
        let mut stderr = BufReader::new(stderr);

        // The child is killed on drop: when this returns an error too.
        let listening = tokio::time::timeout(READY_TIMEOUT, listening(service, &mut stderr))
            .await
            .map_err(|_| RelayError::Timeout { relay })?
            .map_err(|e| RelayError::io(format!("failed to read the {relay}'s stderr"), e))?;
        let Some(address) = listening else {
            let status = child
                .wait()
                .await
                .map_err(|e| RelayError::io(format!("failed to wait for the {relay}"), e))?;
            return Err(RelayError::Exited { relay, status });
        };
        info!(?address, "the {relay} listens in the instance");

        let task = tokio::spawn(async move {
            // Never written: the relay runs as long as it is open.
            let _stdin = stdin;
            // Until it ends: the relay would block on a full pipe.
            while let Ok(Some(line)) = next_line(&mut stderr).await {
                log_line(service, &line);
            }
            let loss = service.loss();
            match child.wait().await {
                Ok(status) => warn!(%status, "the {relay} stopped: {loss}"),
                Err(error) => warn!(%error, "the {relay} stopped, status unknown: {loss}"),
            }
        });
        Ok(Self { task })
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        // The task is never polled again: no log of the relay's end.
        self.task.abort();
    }
}

/// The address in the relay's line saying it listens, or `None` if stderr
/// ends first. Every line before it goes to the log.
async fn listening<R: AsyncBufRead + Unpin>(
    service: Service,
    stderr: &mut R,
) -> io::Result<Option<String>> {
    while let Some(line) = next_line(stderr).await? {
        if let Some(address) = line.strip_prefix(READY) {
            return Ok(Some(String::from_utf8_lossy(address).into_owned()));
        }
        log_line(service, &line);
    }
    Ok(None)
}

/// The next line of the relay's stderr, without its newline, or `None` once
/// stderr ends. At most `MAX_LINE` bytes: the rest of a longer line comes as
/// the next ones.
async fn next_line<R: AsyncBufRead + Unpin>(stderr: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    if stderr.take(MAX_LINE).read_until(b'\n', &mut line).await? == 0 {
        return Ok(None);
    }
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    Ok(Some(line))
}

/// Log a line of the relay's stderr. Written in the instance: debug-escaped,
/// so it cannot pass for a line of celily's own.
fn log_line(service: Service, line: &[u8]) {
    warn!(line = ?String::from_utf8_lossy(line), "{}", service.name());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    #[tokio::test]
    async fn the_relay_keeps_its_stdin_open() {
        // Says it listens, then runs until its stdin ends, like the relay.
        let script =
            "echo 'celily-relay: noise' >&2; echo 'listening on 127.0.0.1:53' >&2; exec cat";

        let relay = Relay::start(Service::Dns, sh(script)).await.unwrap();

        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!relay.task.is_finished(), "the relay's stdin was closed");
    }

    #[tokio::test]
    async fn the_relay_is_waited_for_once_it_stops() {
        let script = "echo 'listening on 127.0.0.1:53' >&2; echo 'celily-relay: gone' >&2";

        let mut relay = Relay::start(Service::Dns, sh(script)).await.unwrap();

        tokio::time::timeout(Duration::from_secs(5), &mut relay.task)
            .await
            .expect("the relay was not waited for")
            .unwrap();
    }

    #[tokio::test]
    async fn a_relay_that_stops_before_listening_is_an_error() {
        let script = "echo 'celily-relay: Address already in use' >&2; exit 3";

        let result = Relay::start(Service::Dns, sh(script)).await;

        let Err(RelayError::Exited { status, .. }) = result else {
            panic!("expected an exit before listening");
        };
        assert_eq!(status.code(), Some(3));
    }

    #[tokio::test]
    async fn stderr_lines_are_read_in_bounded_pieces() {
        let long = vec![b'x'; 3000];
        let stderr = [&long[..], b"\nlistening on 127.0.0.1:53\n"].concat();
        let mut stderr = &stderr[..];

        let mut pieces = Vec::new();
        while let Some(line) = next_line(&mut stderr).await.unwrap() {
            pieces.push(line);
        }

        let max = usize::try_from(MAX_LINE).unwrap();
        assert!(pieces.iter().all(|piece| piece.len() <= max));
        assert_eq!(pieces[..pieces.len() - 1].concat(), long);
        assert_eq!(pieces.last().unwrap(), b"listening on 127.0.0.1:53");
    }
}
