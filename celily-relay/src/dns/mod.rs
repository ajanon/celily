//! The DNS relay: the two directions, over any byte stream to the host.

mod message;
mod table;

use std::io::{self, Read, Write};
use std::net::{SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use self::message::{MAX_LEN, Message};
use self::table::Table;

const POISONED: &str = "a panic ends the process";

/// Relays queries from `socket` to `output` and answers from `input` back,
/// until either direction stops: `Ok` when `input` ends.
///
/// One thread per direction: the host stops reading queries while it cannot
/// write answers, so a single loop could deadlock. The thread left is blocked
/// in I/O std cannot interrupt: not joined, it ends with the process.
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
        .expect("each thread reports, or panics and ends the process")
}

/// Writes each query from `socket` to `output` as a frame, under a relay ID.
fn send_queries(
    socket: &UdpSocket,
    table: &Mutex<Table>,
    mut output: impl Write,
) -> io::Result<()> {
    let mut buffer = vec![0; MAX_LEN];
    loop {
        let (len, client) = socket.recv_from(&mut buffer)?;
        // Never: the socket is IPv4.
        let SocketAddr::V4(client) = client else {
            continue;
        };
        let Some(mut query) = Message::new(&mut buffer[..len]) else {
            continue;
        };
        let relayed = table.lock().expect(POISONED).insert(client, query.id());
        query.set_id(relayed);
        message::write_frame(&mut output, query.as_bytes())?;
    }
}

/// Sends each answer from `input` back to its client, under the client's ID.
fn send_answers(socket: &UdpSocket, table: &Mutex<Table>, mut input: impl Read) -> io::Result<()> {
    let mut buffer = Vec::new();
    while let Some(frame) = message::read_frame(&mut input, &mut buffer)? {
        let Some(mut answer) = Message::new(frame) else {
            continue;
        };
        // None: answered already, or its slot went to a newer query.
        let Some((client, id)) = table.lock().expect(POISONED).take(answer.id()) else {
            continue;
        };
        answer.set_id(id);
        // UDP: the client retries, and its error must not stop the others.
        let _ = socket.send_to(answer.as_bytes(), client);
    }
    Ok(())
}
