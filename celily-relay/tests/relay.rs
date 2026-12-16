//! Runs the relay binary the way celily does: clients on one side, celily's
//! end of the target socket on the other, stdin held open.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

/// How long a test waits for a read, or for the relay's exit.
const TIMEOUT: Duration = Duration::from_secs(5);

/// The relay's `service`, with its target at `socket`.
fn spawn(service: &str, socket: &Path) -> (Child, BufReader<ChildStderr>) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_celily-relay"))
        .arg(service)
        .arg("127.0.0.1:0")
        .arg(format!("unix:{}", socket.display()))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = BufReader::new(child.stderr.take().unwrap());
    (child, stderr)
}

/// The address in the relay's line saying it listens, or `Err` with its
/// stderr if it ends first.
fn listening(stderr: &mut impl BufRead) -> Result<SocketAddr, String> {
    let mut line = String::new();
    stderr.read_line(&mut line).unwrap();
    match line.trim_end().strip_prefix("listening on ") {
        Some(address) => Ok(address.parse().unwrap()),
        None => Err(line),
    }
}

/// The relay's exit status. Kills it and fails the test after `TIMEOUT`.
fn exit_status(child: &mut Child) -> ExitStatus {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            panic!("the relay did not exit");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

struct Forwarder {
    child: Child,
    stdin: ChildStdin,
    address: SocketAddr,
    stderr: BufReader<ChildStderr>,
    /// The target: nobody listens there until a test binds it.
    socket: PathBuf,
    _dir: TempDir,
}

/// Starts the relay's `tcp` service on an ephemeral port, once it is
/// listening.
fn forwarder() -> Forwarder {
    let dir = TempDir::new().unwrap();
    let socket = dir.path().join("http.sock");
    let (mut child, mut stderr) = spawn("tcp", &socket);
    let address = listening(&mut stderr).unwrap();
    Forwarder {
        stdin: child.stdin.take().unwrap(),
        child,
        address,
        stderr,
        socket,
        _dir: dir,
    }
}

/// A connection to the forwarder, and celily's end of it.
fn connect(forwarder: &Forwarder, listener: &UnixListener) -> (TcpStream, UnixStream) {
    let client = TcpStream::connect(forwarder.address).unwrap();
    client.set_read_timeout(Some(TIMEOUT)).unwrap();
    let (upstream, _) = listener.accept().unwrap();
    upstream.set_read_timeout(Some(TIMEOUT)).unwrap();
    (client, upstream)
}

fn read_to_end(mut stream: impl Read) -> Vec<u8> {
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).unwrap();
    bytes
}

#[test]
fn connections_are_passed_on_each_its_own() {
    let forwarder = forwarder();
    let listener = UnixListener::bind(&forwarder.socket).unwrap();
    let (mut first, mut first_upstream) = connect(&forwarder, &listener);
    let (mut second, mut second_upstream) = connect(&forwarder, &listener);

    first.write_all(b"first request").unwrap();
    second.write_all(b"second request").unwrap();
    // Half-closed: the answers still come back.
    first.shutdown(Shutdown::Write).unwrap();
    second.shutdown(Shutdown::Write).unwrap();
    assert_eq!(read_to_end(&first_upstream), b"first request");
    assert_eq!(read_to_end(&second_upstream), b"second request");

    second_upstream.write_all(b"second answer").unwrap();
    first_upstream.write_all(b"first answer").unwrap();
    first_upstream.shutdown(Shutdown::Write).unwrap();
    second_upstream.shutdown(Shutdown::Write).unwrap();
    assert_eq!(read_to_end(&first), b"first answer");
    assert_eq!(read_to_end(&second), b"second answer");
}

#[test]
fn a_target_nobody_listens_on_ends_its_connection_only() {
    let mut forwarder = forwarder();

    let client = TcpStream::connect(forwarder.address).unwrap();
    client.set_read_timeout(Some(TIMEOUT)).unwrap();
    // The end, or a reset: never data.
    assert!(matches!((&client).read(&mut [0]), Ok(0) | Err(_)));
    let mut error = String::new();
    forwarder.stderr.read_line(&mut error).unwrap();
    let socket = forwarder.socket.display().to_string();
    assert!(error.contains(&socket), "{error}");

    // Still forwarding, once celily listens.
    let listener = UnixListener::bind(&forwarder.socket).unwrap();
    let (mut client, upstream) = connect(&forwarder, &listener);
    client.write_all(b"request").unwrap();
    client.shutdown(Shutdown::Write).unwrap();
    assert_eq!(read_to_end(&upstream), b"request");
}

#[test]
fn the_forwarder_ends_with_its_stdin() {
    let mut forwarder = forwarder();
    let listener = UnixListener::bind(&forwarder.socket).unwrap();
    // A connection in progress keeps nothing running.
    let _connection = connect(&forwarder, &listener);

    drop(forwarder.stdin);
    assert!(exit_status(&mut forwarder.child).success());
}

#[test]
fn other_arguments_are_errors() {
    for args in [
        &[][..],
        &["tcp", "127.0.0.1:0"],
        &["tcp", "localhost:0", "unix:/run/http.sock"],
        &["dns", "127.0.0.1:0", "unix:/run/dns.sock"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_celily-relay"))
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(output.stderr.starts_with(b"celily-relay: "), "{args:?}");
    }
}
