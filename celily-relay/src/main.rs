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
//! when stdin ends, 1 on any other error, 101 on a panic.

mod dns;
mod relay;
mod table;

use std::error::Error;
use std::net::{SocketAddrV4, UdpSocket};
use std::process::{self, ExitCode};
use std::{env, io, panic};

const USAGE: &str = "usage: celily-relay <ipv4-address>:<port>";

fn main() -> ExitCode {
    // A panic ends only its own thread: the other direction would run alone.
    // Not `panic = "abort"`: profiles are per workspace, and celily unwinds
    // to run its cleanup.
    let report = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        report(info);
        process::exit(101);
    }));
    match try_main() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("celily-relay: {error}");
            ExitCode::FAILURE
        },
    }
}

fn try_main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = env::args().collect();
    let [_, address] = args.as_slice() else {
        return Err(USAGE.into());
    };
    let socket = UdpSocket::bind(address.parse::<SocketAddrV4>()?)?;
    eprintln!("listening on {}", socket.local_addr()?);
    // stdout carries the frames: nothing else may write to it.
    Ok(relay::run(socket, io::stdin(), io::stdout())?)
}
