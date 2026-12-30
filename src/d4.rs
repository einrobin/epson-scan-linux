//! IEEE 1284.4 ("D4") packet channel on the scanner's second USB interface.
//!
//! It multiplexes named services over one pair of bulk endpoints, with credit-based flow
//! control. Only what is needed to exchange messages with one service is implemented.

use anyhow::{Result, bail};
use std::time::{Duration, Instant};

/// A raw byte pipe to the device.
pub trait Pipe {
    fn write(&mut self, data: &[u8]) -> Result<()>;
    /// Whatever arrives within `timeout`; empty if nothing does.
    fn read(&mut self, timeout: Duration) -> Result<Vec<u8>>;
}

const ENTER: &[u8] = b"\x00\x00\x00\x1b\x01@EJL 1284.4\n@EJL\n@EJL\n";
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const MESSAGE_TIMEOUT: Duration = Duration::from_secs(30);

const INIT: u8 = 0x00;
const OPEN_CHANNEL: u8 = 0x01;
const CLOSE_CHANNEL: u8 = 0x02;
const CREDIT: u8 = 0x03;
const CREDIT_REQUEST: u8 = 0x04;
const EXIT: u8 = 0x08;
const GET_SOCKET_ID: u8 = 0x09;
const ERROR: u8 = 0x7f;
const REPLY: u8 = 0x80;

struct Packet {
    socket: u8,
    credit: u8,
    end_of_message: bool,
    payload: Vec<u8>,
}

/// An open channel to one service.
pub struct Channel<'a> {
    pipe: &'a mut dyn Pipe,
    /// Received bytes that do not form a complete packet yet.
    buf: Vec<u8>,
    socket: u8,
    max_payload: usize,
    /// Packets we may still send / the scanner may still send.
    tx_credit: u16,
    rx_credit: u16,
    message: Vec<u8>,
    message_complete: bool,
}

impl<'a> Channel<'a> {
    pub fn open(pipe: &'a mut dyn Pipe, service: &str) -> Result<Self> {
        let mut c = Channel {
            pipe,
            buf: Vec::new(),
            socket: 0,
            max_payload: 0,
            tx_credit: 0,
            rx_credit: 0,
            message: Vec::new(),
            message_complete: false,
        };
        c.enter()?;
        if let Err(e) = c.open_service(service) {
            c.close();
            return Err(e);
        }
        Ok(c)
    }

    /// Switch the interface to packet mode.
    fn enter(&mut self) -> Result<()> {
        // Drop replies left over from an interrupted session.
        for _ in 0..64 {
            if self.pipe.read(Duration::from_millis(100))?.is_empty() {
                break;
            }
        }
        for _ in 0..3 {
            self.buf.clear();
            self.pipe.write(ENTER)?;
            let end = Instant::now() + COMMAND_TIMEOUT;
            while let Some(left) = remaining(end) {
                self.buf.extend(self.pipe.read(left)?);
                let reply = self
                    .buf
                    .windows(8)
                    .position(|w| w[..4] == [0, 0, 0, 8] && w[6] == 0xc5);
                if let Some(at) = reply {
                    if self.buf[at + 7] != 0 {
                        bail!(
                            "the scanner refused packet mode ({:#04x})",
                            self.buf[at + 7]
                        );
                    }
                    self.buf.drain(..at + 8);
                    return Ok(());
                }
            }
        }
        bail!("the scanner did not answer on its setup channel")
    }

    fn open_service(&mut self, service: &str) -> Result<()> {
        let r = self.command(&[INIT, 0x10])?;
        if r.get(1) != Some(&0) {
            bail!("the scanner refused the setup channel ({r:02x?})");
        }

        let mut get_id = vec![GET_SOCKET_ID];
        get_id.extend_from_slice(service.as_bytes());
        let r = self.command(&get_id)?;
        self.socket = match r[..] {
            [_, 0, id, ..] if id != 0 => id,
            _ => bail!("the scanner has no {service} service"),
        };

        let s = self.socket;
        let request = [OPEN_CHANNEL, s, s, 0xff, 0xff, 0x40, 0x00, 0, 0, 0, 0];
        for attempt in 0.. {
            let r = self.command(&request)?;
            match r[..] {
                [_, 0, _, _, hi, lo, ..] => {
                    self.max_payload = usize::from(u16::from_be_bytes([hi, lo])).saturating_sub(6);
                    if self.max_payload == 0 {
                        bail!("the scanner offered an unusable packet size");
                    }
                    break;
                }
                // Not available right now.
                [_, 4, ..] if attempt < 10 => std::thread::sleep(Duration::from_millis(500)),
                _ => bail!("the scanner refused to open {service} ({r:02x?})"),
            }
        }
        Ok(())
    }

    /// Send one message, given in parts that each start a new packet.
    pub fn send(&mut self, parts: &[&[u8]]) -> Result<()> {
        let max = self.max_payload;
        let chunks: Vec<&[u8]> = parts.iter().flat_map(|p| p.chunks(max)).collect();
        let last = chunks.len().saturating_sub(1);
        for (i, chunk) in chunks.into_iter().enumerate() {
            self.wait_for_credit()?;
            self.tx_credit -= 1;
            self.write_packet(self.socket, 0, i == last, chunk)?;
        }
        Ok(())
    }

    /// Receive one message.
    pub fn receive(&mut self) -> Result<Vec<u8>> {
        let end = Instant::now() + MESSAGE_TIMEOUT;
        while !self.message_complete {
            if self.rx_credit == 0 {
                // Before the command: the data may arrive ahead of its reply.
                self.rx_credit = 1;
                let s = self.socket;
                let r = self.command(&[CREDIT, s, s, 0, 1])?;
                if r.get(1) != Some(&0) {
                    bail!("the scanner rejected flow control ({r:02x?})");
                }
                continue;
            }
            let Some(p) = self.read_packet(end)? else {
                bail!("the scanner did not reply");
            };
            self.dispatch(p)?;
        }
        self.message_complete = false;
        Ok(std::mem::take(&mut self.message))
    }

    /// Close the channel and leave packet mode. Failures no longer matter here.
    pub fn close(&mut self) {
        if self.socket != 0 {
            let s = self.socket;
            let _ = self.command(&[CLOSE_CHANNEL, s, s, 0]);
            self.socket = 0;
        }
        let _ = self.command(&[EXIT]);
    }

    fn wait_for_credit(&mut self) -> Result<()> {
        let end = Instant::now() + MESSAGE_TIMEOUT;
        while self.tx_credit == 0 {
            let s = self.socket;
            let r = self.command(&[CREDIT_REQUEST, s, s, 0xff, 0xff, 0xff, 0xff])?;
            match r[..] {
                [_, 0, _, _, hi, lo, ..] => {
                    let n = u16::from_be_bytes([hi, lo]);
                    self.tx_credit = self.tx_credit.saturating_add(n);
                }
                _ => bail!("the scanner refused to accept data ({r:02x?})"),
            }
            if self.tx_credit == 0 {
                if remaining(end).is_none() {
                    bail!("the scanner is not accepting data");
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        Ok(())
    }

    /// Run a command on the control socket and return the payload of its reply.
    fn command(&mut self, payload: &[u8]) -> Result<Vec<u8>> {
        self.write_packet(0, 1, false, payload)?;
        let end = Instant::now() + COMMAND_TIMEOUT;
        while let Some(p) = self.read_packet(end)? {
            if p.socket == 0 && p.payload.first() == Some(&(payload[0] | REPLY)) {
                return Ok(p.payload);
            }
            self.dispatch(p)?;
        }
        bail!("no reply to setup channel command {:#04x}", payload[0])
    }

    /// Handle a packet that is not the reply to a running command.
    fn dispatch(&mut self, p: Packet) -> Result<()> {
        if p.socket == 0 {
            match p.payload[..] {
                // The scanner lets us send more.
                [CREDIT, a, b, hi, lo] => {
                    if a == self.socket {
                        let n = u16::from_be_bytes([hi, lo]);
                        self.tx_credit = self.tx_credit.saturating_add(n);
                    }
                    self.write_packet(0, 0, false, &[CREDIT | REPLY, 0, a, b])?;
                }
                [ERROR, ..] => bail!("setup channel error ({:02x?})", p.payload),
                _ => log::debug!("ignoring D4 command {:02x?}", p.payload),
            }
        } else if p.socket == self.socket {
            self.tx_credit = self.tx_credit.saturating_add(p.credit.into());
            self.rx_credit = self.rx_credit.saturating_sub(1);
            self.message.extend(p.payload);
            self.message_complete |= p.end_of_message;
        }
        Ok(())
    }

    fn write_packet(&mut self, socket: u8, credit: u8, end: bool, payload: &[u8]) -> Result<()> {
        let len = u16::try_from(payload.len() + 6)?;
        let mut p = vec![socket, socket];
        p.extend(len.to_be_bytes());
        p.extend([credit, end.into()]);
        p.extend(payload);
        self.pipe.write(&p)
    }

    fn read_packet(&mut self, end: Instant) -> Result<Option<Packet>> {
        loop {
            if self.buf.len() >= 6 {
                let len = usize::from(u16::from_be_bytes([self.buf[2], self.buf[3]]));
                if len < 6 {
                    bail!("bad packet on the setup channel ({:02x?})", &self.buf[..6]);
                }
                if self.buf.len() >= len {
                    let p: Vec<u8> = self.buf.drain(..len).collect();
                    return Ok(Some(Packet {
                        socket: p[0],
                        credit: p[4],
                        end_of_message: p[5] & 1 != 0,
                        payload: p[6..].to_vec(),
                    }));
                }
            }
            let Some(left) = remaining(end) else {
                return Ok(None);
            };
            let data = self.pipe.read(left)?;
            self.buf.extend(data);
        }
    }
}

fn remaining(end: Instant) -> Option<Duration> {
    end.checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
}
