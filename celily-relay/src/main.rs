//! Guest side of celily's relays, one service per process, each passing
//! what reaches `<address>` to the target, a socket celily listens on:
//!
//! - `dns <address> <target>` relays UDP queries and answers back to their
//!   clients, framed as over TCP. Queries go out under IDs of the relay's own,
//!   since two clients may pick the same one.
//! - `tcp <address> <target>` gives each TCP connection one of its own to the
//!   target.
//!
//! Prints `listening on <address>` on stderr once bound (`dns`: and
//! connected). Exits 0 when stdin ends (`dns`: or the connection), 1 on any
//! other error, 101 on a panic.

mod dns;
mod target;
mod tcp;

use std::error::Error;
use std::net::{SocketAddr, SocketAddrV4, TcpListener, UdpSocket};
use std::process::{self, ExitCode};
use std::{env, io, panic, thread};

use target::Target;

const USAGE: &str = "usage: celily-relay dns|tcp <ipv4-address>:<port> unix:<path>";

fn main() -> ExitCode {
    // A panic ends only its own thread: the rest would run on, crippled.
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
    let [_, service, address, target] = args.as_slice() else {
        return Err(USAGE.into());
    };
    let target: Target = target.parse()?;
    let address: SocketAddrV4 = address.parse()?;
    match service.as_str() {
        "dns" => {
            let socket = UdpSocket::bind(address)?;
            let stream = target.connect()?;
            ready(socket.local_addr()?);
            Ok(dns::run(socket, stream.try_clone()?, stream)?)
        },
        "tcp" => {
            let listener = TcpListener::bind(address)?;
            ready(listener.local_addr()?);
            tcp::run(&listener, target)
        },
        _ => Err(USAGE.into()),
    }
}

/// Say the service listens at `address`, and exit when stdin ends: celily
/// holds it open, and `lxc exec` closes it if celily is killed.
fn ready(address: SocketAddr) {
    eprintln!("listening on {address}");
    thread::spawn(|| {
        // Never written: wait for its end, or an error.
        let _ = io::copy(&mut io::stdin(), &mut io::sink());
        process::exit(0);
    });
}
