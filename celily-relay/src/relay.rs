//! The two directions of the relay, over any byte stream to the host.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use crate::dns::{self, MAX_LEN, Message};
use crate::table::Table;

const POISONED: &str = "the table lock is never held across a panic";

/// Relays queries from `socket` to `output`, and answers from `input` back to
/// `socket`, until either direction stops. Returns `Ok` when `input` ends.
///
/// Each direction has its own thread: the host stops reading queries while it
/// cannot write answers, so a single loop could deadlock. The thread still
/// running when this returns is blocked in a read or a write that std cannot
/// interrupt: it is not joined, and only ends with the process.
pub fn run(
    socket: UdpSocket,
    input: impl Read + Send + 'static,
    output: impl Write + Send + 'static,
) -> io::Result<()> {
    let socket = Arc::new(socket);
    let table = Arc::new(Mutex::new(Table::new()));
    let (done, stopped) = mpsc::channel();
    thread::spawn({
        let socket = Arc::clone(&socket);
        let table = Arc::clone(&table);
        let done = done.clone();
        move || done.send(send_queries(&socket, &table, output))
    });
    thread::spawn(move || done.send(send_answers(&socket, &table, input)));
    stopped
        .recv()
        .expect("each relay thread reports before it exits")
}

/// Writes each query received on `socket` to `output`, framed, under a relay
/// ID.
fn send_queries(
    socket: &UdpSocket,
    table: &Mutex<Table>,
    mut output: impl Write,
) -> io::Result<()> {
    let mut buffer = vec![0; MAX_LEN];
    loop {
        let (len, client) = socket.recv_from(&mut buffer)?;
        // Bound to an IPv4 address: no other client can reach the socket.
        let SocketAddr::V4(client) = client else {
            continue;
        };
        let Some(mut query) = Message::new(&mut buffer[..len]) else {
            continue;
        };
        let relayed = table.lock().expect(POISONED).insert(client, query.id());
        query.set_id(relayed);
        dns::write_frame(&mut output, query.as_bytes())?;
    }
}

/// Sends each framed answer read from `input` back to the client that asked,
/// under the client's own ID, until `input` ends.
fn send_answers(socket: &UdpSocket, table: &Mutex<Table>, mut input: impl Read) -> io::Result<()> {
    let mut buffer = Vec::new();
    while let Some(frame) = dns::read_frame(&mut input, &mut buffer)? {
        let Some(mut answer) = Message::new(frame) else {
            continue;
        };
        // None: answered already, or its slot went to a newer query.
        let Some((client, id)) = table.lock().expect(POISONED).take(answer.id()) else {
            continue;
        };
        answer.set_id(id);
        // Like any UDP datagram, the answer may be lost: the client retries.
        // One client's failure must not cut the others off.
        let _ = socket.send_to(answer.as_bytes(), client);
    }
    Ok(())
}
