//! The TCP forwarder: each connection to the listener goes on over a
//! connection of its own to the target, both ways, byte for byte.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::target::Target;

/// How long accepting waits after an error before it goes on.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

/// Forwards every connection to `listener` to `target`, for as long as the
/// process runs.
pub fn run(listener: &TcpListener, target: Target) -> ! {
    let target = Arc::new(target);
    loop {
        // Out of file descriptors or threads, or a client gone before its
        // turn: nothing that should end the connections in progress.
        match listener.accept() {
            Ok((client, _)) => {
                let target = Arc::clone(&target);
                if let Err(error) = thread::Builder::new().spawn(move || forward(client, &target)) {
                    eprintln!("celily-relay: {error}");
                }
            },
            Err(error) => {
                eprintln!("celily-relay: {error}");
                thread::sleep(ACCEPT_BACKOFF);
            },
        }
    }
}

/// Connects to `target` and passes bytes both ways, one thread per
/// direction, until both directions end.
fn forward(client: TcpStream, target: &Target) {
    // What comes from the target goes out at once. With Nagle's algorithm, a
    // small write waits for the client to acknowledge the previous one, and a
    // client waiting for the rest of a message delays that (40 ms on Linux).
    // Latency only: forwarded either way.
    let _ = client.set_nodelay(true);
    let upstream = match target.connect() {
        Ok(upstream) => Arc::new(upstream),
        Err(error) => {
            eprintln!("celily-relay: {error}");
            return;
        },
    };
    let client = Arc::new(client);
    let spawned = thread::Builder::new().spawn({
        let (client, upstream) = (Arc::clone(&client), Arc::clone(&upstream));
        move || pass(&*client, &*upstream)
    });
    if let Err(error) = spawned {
        eprintln!("celily-relay: {error}");
        return;
    }
    pass(&*upstream, &*client);
}

/// One end of a forwarded connection, shared by both directions.
trait Stream: Read + Write {
    fn shutdown(&self, how: Shutdown) -> io::Result<()>;
}

impl Stream for &TcpStream {
    fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        TcpStream::shutdown(self, how)
    }
}

impl Stream for &UnixStream {
    fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        UnixStream::shutdown(self, how)
    }
}

/// Copies `from` to `to` until `from` ends, then shuts down writing to `to`:
/// its peer reads the end, and the other direction goes on (a half-closed
/// connection). On an error, shuts both ends down, which wakes up the other
/// direction's thread. Nothing to report: both peers see the connection end.
fn pass(mut from: impl Stream, mut to: impl Stream) {
    if io::copy(&mut from, &mut to).is_ok() {
        let _ = to.shutdown(Shutdown::Write);
    } else {
        let _ = from.shutdown(Shutdown::Both);
        let _ = to.shutdown(Shutdown::Both);
    }
}
