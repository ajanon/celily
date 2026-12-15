//! Runs the relay binary the way celily does: clients on one side, celily's
//! end of the target socket on the other, stdin held open.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, UdpSocket};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

/// How long a test waits for a frame, a datagram, or the relay's exit.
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

struct Relay {
    child: Child,
    stdin: ChildStdin,
    address: SocketAddr,
    /// celily's end of the relay's connection.
    stream: UnixStream,
    /// Kept open: the relay reports its exit error there.
    _stderr: BufReader<ChildStderr>,
    _dir: TempDir,
}

/// Starts the relay's `dns` service on an ephemeral port, once it is
/// listening, and takes its connection.
fn relay() -> Relay {
    let dir = TempDir::new().unwrap();
    let socket = dir.path().join("dns.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (mut child, mut stderr) = spawn("dns", &socket);
    let address = listening(&mut stderr).unwrap();
    // It connects before it says it listens: no wait.
    listener.set_nonblocking(true).unwrap();
    let (stream, _) = listener.accept().expect("connected before listening");
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    Relay {
        stdin: child.stdin.take().unwrap(),
        child,
        address,
        stream,
        _stderr: stderr,
        _dir: dir,
    }
}

/// A DNS header with `id` and nothing else set, then `body`. The relay reads
/// the ID only, so the rest need not be DNS.
fn message(id: [u8; 2], body: &[u8]) -> Vec<u8> {
    let mut message = id.to_vec();
    message.resize(12, 0);
    message.extend_from_slice(body);
    message
}

fn read_frame(input: &mut impl Read) -> Vec<u8> {
    let mut prefix = [0; 2];
    input.read_exact(&mut prefix).unwrap();
    let mut message = vec![0; usize::from(u16::from_be_bytes(prefix))];
    input.read_exact(&mut message).unwrap();
    message
}

fn write_frame(output: &mut impl Write, message: &[u8]) {
    let prefix = u16::try_from(message.len()).unwrap().to_be_bytes();
    output.write_all(&[&prefix, message].concat()).unwrap();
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

fn client() -> UdpSocket {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.set_read_timeout(Some(TIMEOUT)).unwrap();
    socket
}

fn receive(client: &UdpSocket) -> (Vec<u8>, SocketAddr) {
    let mut buffer = [0; 512];
    let (len, from) = client.recv_from(&mut buffer).unwrap();
    (buffer[..len].to_vec(), from)
}

#[test]
fn clients_with_the_same_id_get_their_own_answers() {
    let mut relay = relay();
    let (first, second) = (client(), client());
    let id = [0xab, 0xcd];

    // Shorter than a DNS header: dropped.
    first.send_to(&id, relay.address).unwrap();
    first
        .send_to(&message(id, b"first"), relay.address)
        .unwrap();
    let first_query = read_frame(&mut relay.stream);
    second
        .send_to(&message(id, b"second"), relay.address)
        .unwrap();
    let second_query = read_frame(&mut relay.stream);
    assert_eq!(first_query[2..], message(id, b"first")[2..]);
    assert_eq!(second_query[2..], message(id, b"second")[2..]);
    assert_ne!(first_query[..2], second_query[..2]);

    // Not a relay ID in use: dropped.
    write_frame(&mut relay.stream, &message([0xff, 0xff], b"unknown"));
    let first_relayed = [first_query[0], first_query[1]];
    let second_relayed = [second_query[0], second_query[1]];
    write_frame(
        &mut relay.stream,
        &message(second_relayed, b"second answer"),
    );
    write_frame(&mut relay.stream, &message(first_relayed, b"first answer"));
    assert_eq!(
        receive(&second),
        (message(id, b"second answer"), relay.address)
    );
    assert_eq!(
        receive(&first),
        (message(id, b"first answer"), relay.address)
    );

    // celily closes the connection.
    relay.stream.shutdown(Shutdown::Both).unwrap();
    assert!(exit_status(&mut relay.child).success());
}

#[test]
fn the_relay_ends_with_its_stdin() {
    let mut relay = relay();
    drop(relay.stdin);
    assert!(exit_status(&mut relay.child).success());
}

#[test]
fn a_truncated_frame_is_an_error() {
    let mut relay = relay();
    // Announces 12 bytes, sends 1.
    relay.stream.write_all(&[0, 12, 0xab]).unwrap();
    relay.stream.shutdown(Shutdown::Write).unwrap();
    assert_eq!(exit_status(&mut relay.child).code(), Some(1));
}

#[test]
fn a_target_nobody_listens_on_is_an_error() {
    let dir = TempDir::new().unwrap();
    let socket = dir.path().join("dns.sock");

    let (mut child, mut stderr) = spawn("dns", &socket);

    let error = listening(&mut stderr).unwrap_err();
    assert!(error.contains(&socket.display().to_string()), "{error}");
    assert_eq!(exit_status(&mut child).code(), Some(1));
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
        &["dns", "127.0.0.1:0"],
        &["dns", "127.0.0.1:0", "/run/dns.sock"],
        &["tcp", "127.0.0.1:0"],
        &["tcp", "localhost:0", "unix:/run/http.sock"],
        &["nope", "127.0.0.1:0", "unix:/run/dns.sock"],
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
