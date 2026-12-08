//! The host end of the DNS relay. `celily-relay` runs in the instance,
//! listening on the guest's loopback: it writes the queries it receives to
//! its stdout, framed as over TCP, and sends the answers it reads from its
//! stdin back to their clients. celily serves that pair of pipes with its
//! DNS filter, as one connection.

use std::io;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use super::proxelar::DnsFilter;

/// How long the relay gets to listen, `lxc exec` included.
const READY_TIMEOUT: Duration = Duration::from_secs(10);

/// The relay's line on stderr once it listens, before the address.
const READY: &[u8] = b"listening on ";

/// The longest line of the relay's stderr held in memory. The instance writes
/// there (guest root can, through `/proc/<pid>/fd/2`): a line that never ends
/// would otherwise grow without bound on the host. The relay's own lines are
/// far shorter; a longer one is logged in pieces.
const MAX_LINE: u64 = 1024;

/// Errors that can occur when starting the DNS relay.
#[derive(Debug, thiserror::Error)]
pub enum RelayError {
    /// An I/O error with context describing the operation that failed.
    #[error("{context}: {source}")]
    Io {
        context: &'static str,
        source: io::Error,
    },

    /// The relay did not say it listens in time.
    #[error("the DNS relay did not listen within {} s", READY_TIMEOUT.as_secs())]
    Timeout,

    /// The relay ended before it listened. Its stderr is in the log.
    #[error("the DNS relay stopped before listening ({0})")]
    Exited(ExitStatus),
}

impl RelayError {
    fn io(context: &'static str, source: io::Error) -> Self {
        Self::Io { context, source }
    }
}

/// RAII guard for the DNS relay of one instance.
///
/// Dropping it stops serving the relay and kills the process celily runs it
/// with (`lxc exec`), without logging its end: drop it before the instance
/// is deleted.
pub struct DnsRelay {
    task: JoinHandle<()>,
}

impl DnsRelay {
    /// Run `command`, the relay in the instance, and serve its queries with
    /// `filter` once it listens.
    ///
    /// Past that point nothing is an error: the relay's stderr goes to the
    /// log, and so does its end, after which names no longer resolve in the
    /// instance. It is not restarted: a relay that failed once would likely
    /// fail again.
    pub(crate) async fn start(mut command: Command, filter: DnsFilter) -> Result<Self, RelayError> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| RelayError::io("failed to start the DNS relay", e))?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            unreachable!("all three were piped");
        };
        let mut stderr = BufReader::new(stderr);

        // The child is killed on drop: when this returns an error too.
        let listening = tokio::time::timeout(READY_TIMEOUT, listening(&mut stderr))
            .await
            .map_err(|_| RelayError::Timeout)?
            .map_err(|e| RelayError::io("failed to read the DNS relay's stderr", e))?;
        let Some(address) = listening else {
            let status = child
                .wait()
                .await
                .map_err(|e| RelayError::io("failed to wait for the DNS relay", e))?;
            return Err(RelayError::Exited(status));
        };
        info!(?address, "the DNS relay listens in the instance");

        let task = tokio::spawn(async move {
            // Until it ends: the relay would block on a full pipe.
            let drain = async {
                while let Ok(Some(line)) = next_line(&mut stderr).await {
                    log_line(&line);
                }
            };
            // Ends when the relay closes its stdout; closes its stdin when
            // it does, which ends the relay.
            let serve = async {
                if let Err(error) = filter.serve(tokio::io::join(stdout, stdin)).await {
                    warn!(%error, "the DNS relay connection failed");
                }
            };
            tokio::join!(drain, serve);
            match child.wait().await {
                Ok(status) => warn!(
                    %status,
                    "the DNS relay stopped: names no longer resolve in the instance",
                ),
                Err(error) => warn!(
                    %error,
                    "the DNS relay stopped, status unknown: names no longer resolve in the \
                     instance",
                ),
            }
        });
        Ok(Self { task })
    }
}

impl Drop for DnsRelay {
    fn drop(&mut self) {
        // The task is never polled again: no log of the relay's end.
        self.task.abort();
    }
}

/// The address in the relay's line saying it listens, or `None` if stderr
/// ends first. Every line before it goes to the log.
async fn listening<R: AsyncBufRead + Unpin>(stderr: &mut R) -> io::Result<Option<String>> {
    while let Some(line) = next_line(stderr).await? {
        if let Some(address) = line.strip_prefix(READY) {
            return Ok(Some(String::from_utf8_lossy(address).into_owned()));
        }
        log_line(&line);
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
fn log_line(line: &[u8]) {
    warn!(line = ?String::from_utf8_lossy(line), "DNS relay");
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::*;

    /// A query for blocked.test, type A, class IN, framed as over TCP.
    const QUERY: &[u8] = &[
        0, 30, // length
        0xbe, 0xef, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, // header: ID, RD, one question
        7, b'b', b'l', b'o', b'c', b'k', b'e', b'd', 4, b't', b'e', b's', b't', 0, // name
        0, 1, 0, 1, // type A, class IN
    ];

    fn sh(script: &str, args: &[&Path]) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script, "sh"]).args(args);
        command
    }

    fn filter(dir: &Path) -> DnsFilter {
        // No rule: no query reaches the upstream.
        DnsFilter::new("127.0.0.1:9".parse().unwrap(), &[], dir.to_path_buf())
    }

    #[tokio::test]
    async fn queries_are_served_once_the_relay_listens() {
        let dir = tempfile::tempdir().unwrap();
        let (query, answer) = (dir.path().join("query"), dir.path().join("answer"));
        fs::write(&query, QUERY).unwrap();
        // A relay with one query: closing its stdout ends the connection,
        // which closes its stdin once the answer is written.
        let script = "echo 'listening on 127.0.0.1:53' >&2; cat \"$1\"; exec >&-; cat > \"$2\"";

        let mut relay = DnsRelay::start(sh(script, &[&query, &answer]), filter(dir.path()))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), &mut relay.task)
            .await
            .expect("the relay connection did not end")
            .unwrap();

        let answer = fs::read(&answer).unwrap();
        let length = usize::from(u16::from_be_bytes([answer[0], answer[1]]));
        assert_eq!(answer.len(), 2 + length, "one frame");
        assert_eq!(answer[2..4], [0xbe, 0xef], "the query's ID");
        assert_eq!(answer[4] & 0x80, 0x80, "a response");
        assert_eq!(answer[5] & 0x0f, 3, "NXDOMAIN");
    }

    #[tokio::test]
    async fn a_relay_that_stops_before_listening_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let script = "echo 'celily-relay: Address already in use' >&2; exit 3";

        let result = DnsRelay::start(sh(script, &[]), filter(dir.path())).await;

        let Err(RelayError::Exited(status)) = result else {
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
