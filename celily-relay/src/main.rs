//! Guest side of celily's DNS filter: relays UDP queries to stdout and answers
//! from stdin back to their clients, framed as over TCP. Queries go out under
//! IDs of the relay's own, since two clients may pick the same one.
//!
//! Prints `listening on <address>` on stderr once bound. Exits 0 when stdin
//! ends, 1 on any other error, 101 on a panic.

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
