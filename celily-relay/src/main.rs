//! Guest side of celily's DNS path.
//!
//! Receives DNS queries on a UDP socket and writes them to stdout, framed as
//! over TCP: each one preceded by its length as two bytes (RFC 1035 section
//! 4.2.2). Reads answers framed the same way from stdin, and sends each one
//! back to the client that asked. celily serves the other end of both pipes
//! with its DNS filter.
//!
//! Clients pick their query IDs independently, so two of them may use the same
//! one at once: the relay sends each query under an ID of its own, and puts
//! the client's back into the answer. It reads nothing else of the messages.
//!
//! Prints `listening on <address>` on stderr once the socket is bound. Exits 0
//! when stdin ends, 1 on any other error.

use std::error::Error;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, SocketAddrV4, UdpSocket};
use std::process::ExitCode;
use std::sync::{Arc, Mutex, mpsc};
use std::{env, thread};

const USAGE: &str = "usage: celily-relay <ipv4-address>:<port>";

/// The DNS header: anything shorter is not a DNS message.
const HEADER_LEN: usize = 12;

/// What the two-byte length prefix can carry. Larger than any UDP payload, so
/// a datagram received into a buffer this size is never truncated.
const MAX_MESSAGE: usize = 0xffff;

const POISONED: &str = "the table lock is never held across a panic";

fn main() -> ExitCode {
    match relay() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("celily-relay: {error}");
            ExitCode::FAILURE
        },
    }
}

fn relay() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = env::args().collect();
    let [_, address] = args.as_slice() else {
        return Err(USAGE.into());
    };
    let socket = UdpSocket::bind(address.parse::<SocketAddrV4>()?)?;
    eprintln!("listening on {}", socket.local_addr()?);
    // stdout carries the frames: nothing else may write to it.
    Ok(run(socket, io::stdin(), io::stdout())?)
}

/// Relays queries from `socket` to `output`, and answers from `input` back to
/// `socket`, until either direction stops. Returns `Ok` when `input` ends.
///
/// Each direction has its own thread: the host stops reading queries while it
/// cannot write answers, so a single loop could deadlock. The thread still
/// running when this returns stays blocked until the process exits.
fn run(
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
    let mut frame = vec![0; 2 + MAX_MESSAGE];
    loop {
        let (len, client) = socket.recv_from(&mut frame[2..])?;
        // Bound to an IPv4 address: no other client can reach the socket.
        let SocketAddr::V4(client) = client else {
            continue;
        };
        if len < HEADER_LEN {
            continue;
        }
        let message = &mut frame[2..2 + len];
        let id = u16::from_be_bytes([message[0], message[1]]);
        let relayed = table.lock().expect(POISONED).insert(client, id);
        message[..2].copy_from_slice(&relayed.to_be_bytes());
        let prefix = u16::try_from(len).expect("the buffer holds at most MAX_MESSAGE bytes");
        frame[..2].copy_from_slice(&prefix.to_be_bytes());
        output.write_all(&frame[..2 + len])?;
        output.flush()?;
    }
}

/// Sends each framed answer read from `input` back to the client that asked,
/// under the client's own ID, until `input` ends.
fn send_answers(socket: &UdpSocket, table: &Mutex<Table>, mut input: impl Read) -> io::Result<()> {
    let mut buffer = vec![0; MAX_MESSAGE];
    loop {
        let mut prefix = [0; 2];
        if input.read(&mut prefix[..1])? == 0 {
            return Ok(());
        }
        input.read_exact(&mut prefix[1..])?;
        let message = &mut buffer[..usize::from(u16::from_be_bytes(prefix))];
        input.read_exact(message)?;
        if message.len() < HEADER_LEN {
            continue;
        }
        let relayed = u16::from_be_bytes([message[0], message[1]]);
        // None: answered already, or its slot went to a newer query.
        let Some((client, id)) = table.lock().expect(POISONED).take(relayed) else {
            continue;
        };
        message[..2].copy_from_slice(&id.to_be_bytes());
        // Like any UDP datagram, the answer may be lost: the client retries.
        // One client's failure must not cut the others off.
        let _ = socket.send_to(message, client);
    }
}

/// Maps the IDs the relay sends back to the client that asked, and the ID it
/// used.
///
/// IDs are handed out in order, and an answer frees its slot. A query that
/// never gets one (the host drops the queries it cannot parse or resolve)
/// keeps its slot until the counter wraps around to it. Ceiling: an answer
/// arriving after 65536 newer queries goes to the client of the newest one
/// (which checks the question section), and that client's own answer is
/// dropped. Upgrade path if that ever matters: an `Instant` per slot, and drop
/// a new query when its slot is still recent.
struct Table {
    slots: Box<[Option<(SocketAddrV4, u16)>]>,
    next: u16,
}

impl Table {
    fn new() -> Self {
        Self {
            slots: vec![None; 1 << 16].into_boxed_slice(),
            next: 0,
        }
    }

    /// Records a query `client` sent with `id`, returns the ID to relay it
    /// under.
    fn insert(&mut self, client: SocketAddrV4, id: u16) -> u16 {
        let relayed = self.next;
        self.slots[usize::from(relayed)] = Some((client, id));
        self.next = relayed.wrapping_add(1);
        relayed
    }

    /// The client and ID of the query relayed under `relayed`, once.
    fn take(&mut self, relayed: u16) -> Option<(SocketAddrV4, u16)> {
        self.slots[usize::from(relayed)].take()
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    const CLIENT: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5353);

    #[test]
    fn an_answer_is_delivered_once() {
        let mut table = Table::new();
        let relayed = table.insert(CLIENT, 7);
        assert_eq!(table.take(relayed), Some((CLIENT, 7)));
        assert_eq!(table.take(relayed), None);
    }

    #[test]
    fn the_counter_wraps_around_to_the_oldest_slot() {
        let mut table = Table::new();
        let oldest = table.insert(CLIENT, 1);
        for _ in 1..1 << 16 {
            table.insert(CLIENT, 2);
        }
        assert_eq!(table.insert(CLIENT, 3), oldest);
        assert_eq!(table.take(oldest), Some((CLIENT, 3)));
    }
}
