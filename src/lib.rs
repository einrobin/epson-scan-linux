//! Driver for the Epson ES-60W document scanner (ESC/I-2 over USB and Wi-Fi).
//!
//! Protocol notes: PROTOCOL.md.

pub mod crop;
pub mod d4;
pub mod esci2;
pub mod output;
pub mod scanner;
pub mod transport;
pub mod wifi;

use anyhow::Result;
use transport::{NetTransport, Transport, UsbTransport};

/// How to reach the scanner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Connection {
    Usb,
    Network(String),
}

pub fn connect(c: &Connection) -> Result<Box<dyn Transport>> {
    Ok(match c {
        Connection::Usb => Box::new(UsbTransport::open(false)?),
        Connection::Network(host) => Box::new(NetTransport::connect(host)?),
    })
}

/// Open a scanning session (enters control mode, reads INFO and CAPA).
pub fn open_session(c: &Connection) -> Result<scanner::Session> {
    scanner::Session::open(esci2::Esci2::new(connect(c)?))
}

/// The local machine's IPv4 /24 prefixes (for network discovery).
pub fn local_subnets() -> Vec<String> {
    let mut v = Vec::new();
    if let Ok(s) = std::net::UdpSocket::bind("0.0.0.0:0") {
        // "Connecting" a UDP socket sends nothing; it only selects the outgoing interface.
        if s.connect("192.0.2.1:9").is_ok()
            && let Ok(std::net::SocketAddr::V4(a)) = s.local_addr()
        {
            let o = a.ip().octets();
            v.push(format!("{}.{}.{}", o[0], o[1], o[2]));
        }
    }
    v
}
