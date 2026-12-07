//! Runs the relay binary the way celily does: UDP clients on one side, framed
//! messages on its stdin and stdout.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, UdpSocket};
use std::process::{Child, ChildStderr, Command, Stdio};
use std::time::Duration;

struct Relay {
    child: Child,
    address: SocketAddr,
    /// Kept open: the relay reports its exit error there.
    _stderr: BufReader<ChildStderr>,
}

/// Starts the relay on an ephemeral port, once it is listening.
fn relay() -> Relay {
    let mut child = Command::new(env!("CARGO_BIN_EXE_celily-relay"))
        .arg("127.0.0.1:0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    stderr.read_line(&mut line).unwrap();
    let address = line
        .trim_end()
        .strip_prefix("listening on ")
        .unwrap()
        .parse()
        .unwrap();
    Relay {
        child,
        address,
        _stderr: stderr,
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

fn client() -> UdpSocket {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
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
    let mut stdin = relay.child.stdin.take().unwrap();
    let mut stdout = relay.child.stdout.take().unwrap();
    let (first, second) = (client(), client());
    let id = [0xab, 0xcd];

    // Shorter than a DNS header: dropped.
    first.send_to(&id, relay.address).unwrap();
    first
        .send_to(&message(id, b"first"), relay.address)
        .unwrap();
    let first_query = read_frame(&mut stdout);
    second
        .send_to(&message(id, b"second"), relay.address)
        .unwrap();
    let second_query = read_frame(&mut stdout);
    assert_eq!(first_query[2..], message(id, b"first")[2..]);
    assert_eq!(second_query[2..], message(id, b"second")[2..]);
    assert_ne!(first_query[..2], second_query[..2]);

    // Not a relay ID in use: dropped.
    write_frame(&mut stdin, &message([0xff, 0xff], b"unknown"));
    let first_relayed = [first_query[0], first_query[1]];
    let second_relayed = [second_query[0], second_query[1]];
    write_frame(&mut stdin, &message(second_relayed, b"second answer"));
    write_frame(&mut stdin, &message(first_relayed, b"first answer"));
    assert_eq!(
        receive(&second),
        (message(id, b"second answer"), relay.address)
    );
    assert_eq!(
        receive(&first),
        (message(id, b"first answer"), relay.address)
    );

    drop(stdin);
    assert!(relay.child.wait().unwrap().success());
}

#[test]
fn a_truncated_frame_is_an_error() {
    let mut relay = relay();
    let mut stdin = relay.child.stdin.take().unwrap();
    // Announces 12 bytes, sends 1.
    stdin.write_all(&[0, 12, 0xab]).unwrap();
    drop(stdin);
    assert_eq!(relay.child.wait().unwrap().code(), Some(1));
}
