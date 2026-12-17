//! Host unix sockets forwarded into the instance (socket mounts).
//!
//! For each one, celily listens in its sockets directory, mounted read-only
//! in the instance, and for each connection it accepts, connects to the host
//! socket and copies bytes both ways. Bytes only: nothing reads ancillary
//! data, so the kernel drops the file descriptors a guest sends, and none are
//! sent to it. Host fds in the sandbox would be a way out of it.

use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Semaphore;
use tokio::task::{JoinHandle, JoinSet};
use tracing::{debug, info, warn};

use crate::mount::SocketMount;

/// How long a failed accept waits before the next: out of file descriptors,
/// it would fail again at once.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

/// Errors that can occur when starting socket forwards.
#[derive(Debug, thiserror::Error)]
pub enum ForwardError {
    /// An I/O error with context describing the operation that failed.
    #[error("{context}: {source}")]
    Io { context: String, source: io::Error },
}

/// The socket of socket mount `index`, in the sockets directory.
fn socket_name(index: usize) -> String {
    format!("mount-{index}.sock")
}

/// RAII guard for the socket forwards of one instance.
///
/// Dropping it stops listening and ends every forwarded connection. The
/// sockets stay in the directory: whoever removes it removes them.
pub struct SocketForwards {
    tasks: Vec<JoinHandle<()>>,
}

impl SocketForwards {
    /// Listen for each of `sockets` in `dir`, as [`socket_name`] of its
    /// index, open to all: the instance maps no owner of it. Call before
    /// `dir` is mounted, while nothing else reaches it: chmod goes by path.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "NetworkIsolation starts it, next commit")
    )]
    pub(crate) fn start(dir: &Path, sockets: &[SocketMount]) -> Result<Self, ForwardError> {
        // Built first: a failure drops it, and stops what already runs.
        let mut forwards = Self {
            tasks: Vec::with_capacity(sockets.len()),
        };
        for (index, socket) in sockets.iter().enumerate() {
            let path = dir.join(socket_name(index));
            let context = |source| ForwardError::Io {
                context: format!("listening for {}", socket.source.display()),
                source,
            };
            let listener = UnixListener::bind(&path).map_err(context)?;
            fs::set_permissions(&path, Permissions::from_mode(0o666)).map_err(context)?;
            info!(
                source = %socket.source.display(),
                target = %socket.target.display(),
                "forwarding a host socket",
            );
            forwards
                .tasks
                .push(tokio::spawn(serve(listener, socket.clone())));
        }
        Ok(forwards)
    }
}

impl Drop for SocketForwards {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// Accept connections for `socket` until aborted, at most
/// `max_connections` of them forwarded at once. Warnings come once per
/// streak, not per connection: the instance decides how many there are, and
/// the log is the user's terminal.
async fn serve(listener: UnixListener, socket: SocketMount) {
    let permits = Arc::new(Semaphore::new(socket.max_connections.get()));
    let unreachable = Arc::new(AtomicBool::new(false));
    let mut full = false;
    // Owned here: aborting this task drops it, which ends every connection.
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((guest, _)) => {
                    let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
                        if !full {
                            warn!(
                                source = %socket.source.display(),
                                max_connections = socket.max_connections,
                                "socket mount full: the instance's new connections are \
                                 closed until one ends",
                            );
                            full = true;
                        }
                        continue;
                    };
                    full = false;
                    let source = socket.source.clone();
                    let unreachable = Arc::clone(&unreachable);
                    connections.spawn(async move {
                        forward(guest, &source, &unreachable).await;
                        drop(permit);
                    });
                },
                Err(error) => {
                    warn!(%error, source = %socket.source.display(), "socket mount: accept failed");
                    tokio::time::sleep(ACCEPT_BACKOFF).await;
                },
            },
            Some(_) = connections.join_next() => {},
        }
    }
}

/// Connect to `source` and copy bytes both ways until both sides are done.
///
/// By path, each time: a restarted service makes a new socket there, and the
/// path finds it.
// Ceiling: the path is resolved again for each connection, while the caller
// checked it once: a host process swapping it in between is trusted. Upgrade
// path: a checked directory fd, connecting through /proc/self/fd.
async fn forward(mut guest: UnixStream, source: &Path, unreachable: &AtomicBool) {
    let mut host = match UnixStream::connect(source).await {
        Ok(host) => host,
        Err(error) => {
            if !unreachable.swap(true, Ordering::Relaxed) {
                warn!(%error, source = %source.display(), "socket mount: host socket unreachable");
            }
            return;
        },
    };
    unreachable.store(false, Ordering::Relaxed);
    if let Err(error) = tokio::io::copy_bidirectional(&mut guest, &mut host).await {
        debug!(%error, source = %source.display(), "socket mount: connection ended");
    }
}

#[cfg(test)]
mod tests {
    use std::io::IoSlice;
    use std::num::NonZeroUsize;
    use std::os::fd::AsRawFd;
    use std::path::PathBuf;

    use nix::sys::socket::{ControlMessage, ControlMessageOwned, MsgFlags, recvmsg, sendmsg};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    /// A host service: echoes each connection back, prefixed with `tag`.
    fn echo(path: &Path, tag: &'static [u8]) -> JoinHandle<()> {
        let listener = UnixListener::bind(path).unwrap();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buf = [0; 64];
                    while let Ok(n @ 1..) = stream.read(&mut buf).await {
                        stream.write_all(tag).await.unwrap();
                        stream.write_all(&buf[..n]).await.unwrap();
                    }
                });
            }
        })
    }

    fn mount(source: PathBuf, max_connections: usize) -> SocketMount {
        SocketMount {
            source,
            target: "/home/dev/x.sock".into(),
            max_connections: NonZeroUsize::new(max_connections).unwrap(),
        }
    }

    async fn round_trip(stream: &mut UnixStream, message: &[u8]) -> Vec<u8> {
        stream.write_all(message).await.unwrap();
        let mut buf = [0; 64];
        let n = stream.read(&mut buf).await.unwrap();
        buf[..n].to_vec()
    }

    /// Bytes go both ways, and a restarted service is found again by path.
    #[tokio::test]
    async fn forwards_by_path_each_time() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("host.sock");
        let service = echo(&source, b"one:");
        let _forwards = SocketForwards::start(tmp.path(), &[mount(source.clone(), 4)]).unwrap();
        let guest = tmp.path().join("mount-0.sock");
        let mode = fs::metadata(&guest).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o666);

        let mut first = UnixStream::connect(&guest).await.unwrap();
        assert_eq!(round_trip(&mut first, b"ping").await, b"one:ping");

        service.abort();
        fs::remove_file(&source).unwrap();
        let _service = echo(&source, b"two:");
        let mut second = UnixStream::connect(&guest).await.unwrap();
        assert_eq!(round_trip(&mut second, b"ping").await, b"two:ping");
    }

    /// Past `max_connections`, connections are closed at once; one ending
    /// makes room again.
    #[tokio::test]
    async fn caps_connections() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("host.sock");
        let _service = echo(&source, b"");
        let _forwards = SocketForwards::start(tmp.path(), &[mount(source, 1)]).unwrap();
        let guest = tmp.path().join("mount-0.sock");

        let mut held = UnixStream::connect(&guest).await.unwrap();
        assert_eq!(round_trip(&mut held, b"a").await, b"a");
        let mut refused = UnixStream::connect(&guest).await.unwrap();
        assert_eq!(refused.read(&mut [0; 1]).await.unwrap(), 0);

        drop(held);
        for _ in 0..100 {
            // Closed while the room is not made yet: the write may fail too.
            let mut next = UnixStream::connect(&guest).await.unwrap();
            if next.write_all(b"b").await.is_ok() && matches!(next.read(&mut [0; 1]).await, Ok(1)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the ended connection never made room");
    }

    /// Dropping the forwards ends the connections they carry.
    #[tokio::test]
    async fn drop_ends_connections() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("host.sock");
        let _service = echo(&source, b"");
        let forwards = SocketForwards::start(tmp.path(), &[mount(source, 4)]).unwrap();
        let mut stream = UnixStream::connect(tmp.path().join("mount-0.sock"))
            .await
            .unwrap();
        assert_eq!(round_trip(&mut stream, b"a").await, b"a");

        drop(forwards);
        let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut [0; 1])).await;
        assert_eq!(read.unwrap().unwrap(), 0);
    }

    /// A file descriptor the guest sends does not reach the host service.
    #[tokio::test]
    async fn file_descriptors_are_not_forwarded() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("host.sock");
        let host = std::os::unix::net::UnixListener::bind(&source).unwrap();
        let _forwards = SocketForwards::start(tmp.path(), &[mount(source, 4)]).unwrap();
        let guest =
            std::os::unix::net::UnixStream::connect(tmp.path().join("mount-0.sock")).unwrap();

        let file = tempfile::tempfile().unwrap();
        let fds = [file.as_raw_fd()];
        let sent = sendmsg::<()>(
            guest.as_raw_fd(),
            &[IoSlice::new(b"x")],
            &[ControlMessage::ScmRights(&fds)],
            MsgFlags::empty(),
            None,
        );
        assert_eq!(sent.unwrap(), 1);

        let received = tokio::task::spawn_blocking(move || {
            let (service, _) = host.accept().unwrap();
            let mut buf = [0; 1];
            let mut iov = [std::io::IoSliceMut::new(&mut buf)];
            let mut space = nix::cmsg_space!([std::os::fd::RawFd; 1]);
            let msg = recvmsg::<()>(
                service.as_raw_fd(),
                &mut iov,
                Some(&mut space),
                MsgFlags::empty(),
            )
            .unwrap();
            let fds = msg
                .cmsgs()
                .unwrap()
                .filter(|cmsg| matches!(cmsg, ControlMessageOwned::ScmRights(_)))
                .count();
            (msg.bytes, fds)
        })
        .await
        .unwrap();
        assert_eq!(received, (1, 0));
    }
}
